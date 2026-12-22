//! 1:1 `oh-my-soup` interactive graphical TUI frontend for `oms-next`
//! (`#[cfg(feature = "frontend-tui")]`).
//!
//! Launches cleanly in both full-featured builds and ultra-lean core-only builds
//! (default = `["frontend-tui"]`), supporting live provider/model/mode/goal hot-swapping,
//! R16 physically separated trusted approvals, canonical `AssistantReasoningDelta` streaming,
//! single-channel FIFO worker dispatch, Verus-verified `/compact`, read-only `/btw`,
//! scoped `/memory`, real `/beads` & `/board` inspection, safe `--config`-aware UI preference
//! persistence, and graceful observer + confined tool teardown.

#![forbid(unsafe_code)]

mod commands;
mod live_stack;
mod notices;
mod prompt;
mod reports;

use std::{path::PathBuf, sync::Arc, time::Duration};

use oms_contracts::{BranchId, EngineEvent, LeaseEpoch, RunId, SessionId};
use oms_frontend_tui::{
    ComposerShapeId, InteractiveRuntimeUpdate, InteractiveTuiSession, NoticeLevel, OmsTheme,
    ThinkingEffort, TrustedTuiApprovalChannel, UiChromeConfig, WorkerRequest,
};
use oms_runtime::AutoApproveTrustedChannel;
use oms_sdk::TrustedApprovalChannel;
use tokio::sync::{mpsc, watch};

use self::{
    commands::handle_runtime_command,
    live_stack::{LiveStackHandle, launch_live_stack, teardown_live_stack},
    notices::collapse_single_line,
    prompt::handle_user_prompt,
};
use crate::{
    config::{OmsNextConfig, OmsResult, detect_git_status},
    modules::{all_module_entries, compiled_module_features},
    ops::print_notices,
    runtime_stack::{RuntimeLaunchOptions, SESSION_FLUSH_LIMIT},
    termination::interrupted,
};

const LEAN_CORE_MODEL_LABEL: &str = "lean core (run /provider or oms-next init)";
const OFFLINE_MODEL_LABEL: &str = "offline";
const DEFAULT_CONTEXT_WINDOW_TOKENS: u64 = 131_072;
/// Longest wait for the running turn to end when the UI closes.
const TURN_END_LIMIT: Duration = Duration::from_secs(3);

struct TuiWorkerState {
    cfg: OmsNextConfig,
    config_path: Option<PathBuf>,
    opts: RuntimeLaunchOptions,
    approval_impl: Arc<dyn TrustedApprovalChannel>,
    update_tx: mpsc::Sender<InteractiveRuntimeUpdate>,
    /// The run that the user cancels with `Esc`.
    turn_cancel_rx: watch::Receiver<Option<RunId>>,
    active: Option<LiveStackHandle>,
    current_effort: ThinkingEffort,
    current_goal: Option<String>,
    offline: bool,
    offline_reason: Option<String>,
}

/// Launch the interactive 60 FPS `oh-my-soup` graphical TUI for `oms-next`.
///
/// Boots directly into the graphical TUI even in lean core-only builds where no provider
/// is compiled or configured yet, guiding the operator via inline `SETUP` notices and
/// live slash commands (`/provider`, `/model`, `/mode`, `/goal`, `/compact`, `/btw`,
/// `/tools`, `/memory`, `/beads`, `/board`, `/doctor`, `/theme`, `/shape`, `/quit`).
#[expect(
    clippy::let_underscore_must_use,
    reason = "startup notices and the shutdown signal are best-effort; a closed receiver means there is nobody left to tell"
)]
pub async fn run_interactive_tui(
    cfg: OmsNextConfig,
    config_path: Option<PathBuf>,
    opts: RuntimeLaunchOptions,
    offline: bool,
    theme_override: Option<String>,
    shape_override: Option<String>,
) -> OmsResult<()> {
    let resolved_theme = theme_override
        .as_deref()
        .and_then(OmsTheme::builtin)
        .or_else(|| OmsTheme::builtin(&cfg.theme))
        .map_or_else(|| "dark".to_owned(), |theme| theme.name);

    let resolved_shape = shape_override
        .as_deref()
        .and_then(ComposerShapeId::parse)
        .or_else(|| ComposerShapeId::parse(&cfg.composer_shape))
        .unwrap_or(ComposerShapeId::Band);

    let (approval_channel, approval_driver, _untrusted_ui_handle) =
        TrustedTuiApprovalChannel::new_isolated(32, Duration::from_secs(300));
    let approval_impl: Arc<dyn TrustedApprovalChannel> = if opts.auto_approve {
        Arc::new(AutoApproveTrustedChannel)
    } else {
        Arc::new(approval_channel)
    };

    let (update_tx, update_rx) = mpsc::channel::<InteractiveRuntimeUpdate>(1024);
    // `H5` & `H6`: Single FIFO `WorkerRequest` channel preserving exact submission order
    // between user prompts and slash commands without ever blocking the UI event loop.
    let (req_tx, mut req_rx) = mpsc::channel::<WorkerRequest>(32);
    let (unused_prompt_tx, _unused_prompt_rx) = mpsc::channel::<String>(1);
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    // The worker is busy while a turn runs, so a request to cancel it has its own channel.
    let (turn_cancel_tx, turn_cancel_rx) = watch::channel(None);

    let (git_branch, git_dirty) = detect_git_status(&opts.workspace).await;
    let home_dir = std::env::var("HOME").ok();

    let mut initial_active: Option<LiveStackHandle> = None;
    let mut initial_offline_reason: Option<String> = None;

    let initial_effort_fallback = opts
        .thinking_effort_override
        .as_deref()
        .and_then(ThinkingEffort::parse)
        .or_else(|| ThinkingEffort::parse(&cfg.thinking_effort))
        .unwrap_or(ThinkingEffort::High);

    let (model_label, thinking_effort, context_window_tokens, initial_status_label) = if offline {
        let reason = "Running in --offline mode. Local UI & inspection slash commands (/theme, /shape, /provider, /doctor, /memory, /beads, /board) are active; run /provider <name> or restart without --offline to chat.".to_owned();
        initial_offline_reason = Some(reason.clone());
        let _ = update_tx.try_send(InteractiveRuntimeUpdate::Engine(
            EngineEvent::SessionReady {
                session_id: SessionId::initial(),
                branch_id: BranchId::initial(),
                lease_epoch: LeaseEpoch::initial(),
            },
        ));
        let _ = update_tx.try_send(InteractiveRuntimeUpdate::ChromeUpdate {
            model_label: None,
            thinking_effort: None,
            context_window_tokens: None,
            status_label: Some(OFFLINE_MODEL_LABEL.to_owned()),
        });
        let _ = update_tx.try_send(InteractiveRuntimeUpdate::Notice {
            level: NoticeLevel::Warning,
            code: "OFFLINE".to_owned(),
            message: reason,
        });
        (
            OFFLINE_MODEL_LABEL.to_owned(),
            initial_effort_fallback,
            DEFAULT_CONTEXT_WINDOW_TOKENS,
            OFFLINE_MODEL_LABEL.to_owned(),
        )
    } else {
        match launch_live_stack(&cfg, &opts, Arc::clone(&approval_impl), update_tx.clone()).await {
            Ok(live) => {
                let model = live.stack.provider_spec.display_name.clone();
                let effort = ThinkingEffort::parse(&live.stack.provider_spec.thinking_effort)
                    .unwrap_or(initial_effort_fallback);
                let ctx_win = live.stack.provider_spec.context_window_tokens.max(1);
                let status = format!("Ready ({})", live.stack.mode.as_str());

                if !live.stack.skipped_notices.is_empty() {
                    let _ = update_tx.try_send(InteractiveRuntimeUpdate::Notice {
                        level: NoticeLevel::Warning,
                        code: "STARTUP".to_owned(),
                        message: collapse_single_line(&live.stack.skipped_notices.join(" · ")),
                    });
                }
                initial_active = Some(live);
                (model, effort, ctx_win, status)
            }
            Err(reason) => {
                initial_offline_reason = Some(reason.clone());
                let compiled = compiled_module_features();
                let compiled_list = if compiled.is_empty() {
                    "core-only".to_owned()
                } else {
                    compiled.join(", ")
                };
                let setup_msg = format!(
                    "{} | Compiled ({}/{}): {} | Next: run `oms-next init`, or `oms-next module enable provider-anthropic && oms-next module apply`, or `/provider`.",
                    collapse_single_line(&reason),
                    compiled.len(),
                    all_module_entries().len(),
                    compiled_list
                );

                let _ = update_tx.try_send(InteractiveRuntimeUpdate::Engine(
                    EngineEvent::SessionReady {
                        session_id: SessionId::initial(),
                        branch_id: BranchId::initial(),
                        lease_epoch: LeaseEpoch::initial(),
                    },
                ));
                let _ = update_tx.try_send(InteractiveRuntimeUpdate::ChromeUpdate {
                    model_label: None,
                    thinking_effort: None,
                    context_window_tokens: None,
                    status_label: Some(LEAN_CORE_MODEL_LABEL.to_owned()),
                });
                let _ = update_tx.try_send(InteractiveRuntimeUpdate::Notice {
                    level: NoticeLevel::Warning,
                    code: "SETUP".to_owned(),
                    message: setup_msg,
                });

                (
                    LEAN_CORE_MODEL_LABEL.to_owned(),
                    initial_effort_fallback,
                    DEFAULT_CONTEXT_WINDOW_TOKENS,
                    LEAN_CORE_MODEL_LABEL.to_owned(),
                )
            }
        }
    };

    let chrome = UiChromeConfig {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        model_label,
        thinking_effort,
        cwd_display: opts.workspace.to_string_lossy().into_owned(),
        home_dir,
        git_branch,
        git_dirty,
        context_window_tokens,
        composer_shape: resolved_shape,
        theme_name: resolved_theme,
        ..UiChromeConfig::default()
    };

    let initial_goal = opts.goal_override.clone();
    let mut worker_state = TuiWorkerState {
        cfg,
        config_path,
        opts,
        approval_impl,
        update_tx,
        turn_cancel_rx,
        active: initial_active,
        current_effort: thinking_effort,
        current_goal: initial_goal,
        offline,
        offline_reason: initial_offline_reason,
    };

    let worker_handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                () = wait_for_shutdown(&mut shutdown_rx) => {
                    break;
                }
                maybe_req = req_rx.recv() => {
                    match maybe_req {
                        Some(WorkerRequest::Prompt(prompt)) => {
                            if handle_user_prompt(&mut worker_state, prompt, &mut shutdown_rx).await {
                                break;
                            }
                        }
                        Some(WorkerRequest::Command(cmd)) => {
                            if Box::pin(handle_runtime_command(&mut worker_state, &cmd, &mut shutdown_rx)).await {
                                break;
                            }
                        }
                        None => break,
                    }
                }
            }
        }

        teardown_live_stack(worker_state.active.take()).await
    });

    let mut tui_session =
        InteractiveTuiSession::new(chrome, approval_driver, update_rx, unused_prompt_tx)
            .with_worker_request_tx(req_tx)
            .with_turn_cancel_tx(turn_cancel_tx);
    tui_session.state.dock.status_label = initial_status_label;

    // Dropping `run_terminal` restores the terminal. Ctrl-C is a key press here, so SIGINT only
    // comes from another process.
    let run_res = tokio::select! {
        biased;
        message = interrupted() => Err(message),
        res = tui_session.run_terminal() => {
            res.map_err(|error| format!("interactive TUI session error: {error}"))
        }
    };

    // Closing `tui_session` drops `req_tx` and signals `shutdown_tx` so any in-flight
    // turn cancels cooperatively and runs graceful observer + confined tool teardown.
    drop(tui_session);
    let _ = shutdown_tx.send(true);
    let abort_handle = worker_handle.abort_handle();
    match tokio::time::timeout(TURN_END_LIMIT + SESSION_FLUSH_LIMIT, worker_handle).await {
        Ok(Ok(notice)) => print_notices(notice.as_slice()),
        Ok(Err(_)) => {}
        Err(_) => abort_handle.abort(),
    }

    run_res
}

async fn wait_for_shutdown(shutdown_rx: &mut watch::Receiver<bool>) {
    if *shutdown_rx.borrow() {
        return;
    }
    while shutdown_rx.changed().await.is_ok() {
        if *shutdown_rx.borrow() {
            return;
        }
    }
}
