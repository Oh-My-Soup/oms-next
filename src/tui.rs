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

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use oms_contracts::{
    BranchId, EngineEvent, ExecutionContextScope, LeaseEpoch, RunId, SessionId, TurnId,
};
use oms_frontend_tui::{
    ComposerShapeId, InteractiveRuntimeUpdate, InteractiveTuiSession, NoticeLevel, OmsTheme,
    ThinkingEffort, TrustedTuiApprovalChannel, UiChromeConfig, WorkerRequest,
};
use oms_runtime::{AutoApproveTrustedChannel, DEFAULT_EVENT_CHANNEL_CAPACITY};
use oms_sdk::{CancelSignal, TrustedApprovalChannel};
use serde_json::Value;
use tokio::sync::{Notify, broadcast, mpsc, watch};

use crate::{
    config::{
        ExecutionModeChoice, OmsNextConfig, OmsResult, default_config_path, detect_git_status,
        resolve_workspace_policy,
    },
    doctor::TOTAL_VERUS_PROOFS,
    modules::{ModuleSlot, all_module_entries, compiled_module_features, format_enable_hint},
    providers::{
        ProviderKind, discover_provider_statuses, parse_model_target_for_provider,
        spec_supports_thinking_effort,
    },
    runtime_stack::{
        ActiveRuntimeStack, BeadsSummaryReport, BoardSummaryReport, MemoryInspectionReport,
        RuntimeLaunchOptions, build_runtime_stack, inspect_beads_summary, inspect_board_summary,
        query_memory_status_and_recall, scrub_with_redactor,
    },
    termination::interrupted,
};

const LEAN_CORE_MODEL_LABEL: &str = "lean core (run /provider or oms-next init)";
const OFFLINE_MODEL_LABEL: &str = "offline";
const DEFAULT_CONTEXT_WINDOW_TOKENS: u64 = 131_072;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
const FORWARDER_SYNC_TIMEOUT: Duration = Duration::from_millis(50);

struct TurnForwardMetrics {
    lagged: AtomicBool,
    streamed_chars: AtomicU64,
    last_terminal_run_id: AtomicU64,
    saw_text_by_turn: StdMutex<BTreeMap<u64, usize>>,
    terminal_notify: Notify,
}

impl TurnForwardMetrics {
    fn new() -> Self {
        Self {
            lagged: AtomicBool::new(false),
            streamed_chars: AtomicU64::new(0),
            last_terminal_run_id: AtomicU64::new(0),
            saw_text_by_turn: StdMutex::new(BTreeMap::new()),
            terminal_notify: Notify::new(),
        }
    }

    fn reset_for_turn(&self) {
        self.lagged.store(false, Ordering::Release);
        self.streamed_chars.store(0, Ordering::Release);
        self.last_terminal_run_id.store(0, Ordering::Release);
        if let Ok(mut map) = self.saw_text_by_turn.lock() {
            map.clear();
        }
    }

    fn record_text_delta(&self, turn_id: TurnId, len: usize) {
        if let Ok(mut map) = self.saw_text_by_turn.lock() {
            let entry = map.entry(turn_id.as_u64()).or_insert(0);
            *entry = entry.saturating_add(len);
        }
    }

    fn saw_text_len_for(&self, turn_id: TurnId) -> usize {
        self.saw_text_by_turn
            .lock()
            .ok()
            .and_then(|map| map.get(&turn_id.as_u64()).copied())
            .unwrap_or(0)
    }
}

struct LiveStackHandle {
    stack: ActiveRuntimeStack,
    event_forwarder: tokio::task::JoinHandle<()>,
    metrics: Arc<TurnForwardMetrics>,
}

struct TuiWorkerState {
    cfg: OmsNextConfig,
    config_path: Option<PathBuf>,
    opts: RuntimeLaunchOptions,
    approval_impl: Arc<dyn TrustedApprovalChannel>,
    update_tx: mpsc::Sender<InteractiveRuntimeUpdate>,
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
                            if handle_runtime_command(&mut worker_state, &cmd, &mut shutdown_rx).await {
                                break;
                            }
                        }
                        None => break,
                    }
                }
            }
        }

        teardown_live_stack(worker_state.active.take(), None).await;
    });

    let mut tui_session =
        InteractiveTuiSession::new(chrome, approval_driver, update_rx, unused_prompt_tx)
            .with_worker_request_tx(req_tx);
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
    if tokio::time::timeout(SHUTDOWN_TIMEOUT, worker_handle)
        .await
        .is_err()
    {
        abort_handle.abort();
    }

    run_res
}

#[expect(
    clippy::let_underscore_must_use,
    reason = "telemetry is advisory; a full or closed UI channel may drop a sample"
)]
async fn launch_live_stack(
    cfg: &OmsNextConfig,
    opts: &RuntimeLaunchOptions,
    approval_impl: Arc<dyn TrustedApprovalChannel>,
    update_tx: mpsc::Sender<InteractiveRuntimeUpdate>,
) -> OmsResult<LiveStackHandle> {
    let (coord_event_tx, mut coord_event_rx) =
        broadcast::channel::<EngineEvent>(DEFAULT_EVENT_CHANNEL_CAPACITY);

    // `M7`: Do NOT wire an out-of-band `AtomicU64` turn-ID thinking callback.
    // All providers emit `ProviderEvent::ReasoningDelta`, which `SessionCoordinator`
    // redacts and emits as canonical `EngineEvent::AssistantReasoningDelta` bound to
    // the exact `(run_id, turn_id)`.
    let stack = build_runtime_stack(cfg, opts, approval_impl, Some(coord_event_tx), None).await?;

    let metrics = Arc::new(TurnForwardMetrics::new());
    let metrics_for_events = Arc::clone(&metrics);
    let update_tx_events = update_tx;

    let event_forwarder = tokio::spawn(async move {
        let mut turn_started_at = Instant::now();
        loop {
            match coord_event_rx.recv().await {
                Ok(ev) => {
                    let terminal_run_id = match &ev {
                        EngineEvent::TurnStarted { .. } => {
                            turn_started_at = Instant::now();
                            None
                        }
                        EngineEvent::AssistantTextDelta { turn_id, delta, .. }
                            if !delta.is_empty() =>
                        {
                            metrics_for_events.record_text_delta(*turn_id, delta.len());
                            let total_chars = metrics_for_events
                                .streamed_chars
                                .fetch_add(delta.len() as u64, Ordering::Relaxed)
                                .saturating_add(delta.len() as u64);
                            let elapsed = turn_started_at.elapsed().as_secs_f64();
                            if elapsed >= 0.1 {
                                #[expect(
                                    clippy::cast_precision_loss,
                                    reason = "approximate token rate for display"
                                )]
                                let est_toks = (total_chars as f64) / 4.0;
                                let _ = update_tx_events.try_send(
                                    InteractiveRuntimeUpdate::Telemetry {
                                        tok_per_sec: Some(est_toks / elapsed),
                                        context_used_tokens: None,
                                    },
                                );
                            }
                            None
                        }
                        EngineEvent::AssistantReasoningDelta { delta, .. } if !delta.is_empty() => {
                            let total_chars = metrics_for_events
                                .streamed_chars
                                .fetch_add(delta.len() as u64, Ordering::Relaxed)
                                .saturating_add(delta.len() as u64);
                            let elapsed = turn_started_at.elapsed().as_secs_f64();
                            if elapsed >= 0.1 {
                                #[expect(
                                    clippy::cast_precision_loss,
                                    reason = "approximate token rate for display"
                                )]
                                let est_toks = (total_chars as f64) / 4.0;
                                let _ = update_tx_events.try_send(
                                    InteractiveRuntimeUpdate::Telemetry {
                                        tok_per_sec: Some(est_toks / elapsed),
                                        context_used_tokens: None,
                                    },
                                );
                            }
                            None
                        }
                        EngineEvent::TurnCompleted { run_id, .. }
                        | EngineEvent::TurnFailed { run_id, .. } => Some(run_id.as_u64()),
                        _ => None,
                    };

                    if update_tx_events
                        .send(InteractiveRuntimeUpdate::Engine(ev))
                        .await
                        .is_err()
                    {
                        break;
                    }

                    if let Some(rid) = terminal_run_id {
                        metrics_for_events
                            .last_terminal_run_id
                            .store(rid, Ordering::Release);
                        metrics_for_events.terminal_notify.notify_waiters();
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    metrics_for_events.lagged.store(true, Ordering::Release);
                    metrics_for_events.terminal_notify.notify_waiters();
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    Ok(LiveStackHandle {
        stack,
        event_forwarder,
        metrics,
    })
}

async fn teardown_live_stack(
    active: Option<LiveStackHandle>,
    update_tx: Option<&mpsc::Sender<InteractiveRuntimeUpdate>>,
) {
    let Some(mut live) = active else {
        return;
    };
    if let Err(err) = live.stack.shutdown_gracefully().await {
        if let Some(tx) = update_tx {
            send_notice(
                tx,
                NoticeLevel::Warning,
                "SHUTDOWN",
                &format!("Cleanup warning during runtime teardown: {err}"),
            )
            .await;
        }
    }
    drop(live.stack);
    let abort = live.event_forwarder.abort_handle();
    if tokio::time::timeout(Duration::from_secs(2), live.event_forwarder)
        .await
        .is_err()
    {
        abort.abort();
    }
}

async fn wait_for_forwarder_terminal(metrics: &TurnForwardMetrics, expected_run_id: Option<u64>) {
    let deadline = tokio::time::Instant::now() + FORWARDER_SYNC_TIMEOUT;
    loop {
        let notified = metrics.terminal_notify.notified();
        let seen = metrics.last_terminal_run_id.load(Ordering::Acquire);
        let matched = match expected_run_id {
            Some(rid) => seen == rid,
            None => seen != 0,
        };
        if matched || metrics.lagged.load(Ordering::Acquire) {
            return;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return;
        }
        let remaining = deadline.saturating_duration_since(now);
        if tokio::time::timeout(remaining, notified).await.is_err() {
            return;
        }
    }
}

/// Returns `true` if shutdown was signaled while processing the prompt.
#[expect(
    clippy::let_underscore_must_use,
    reason = "a closed UI or cancel receiver means the session is shutting down"
)]
async fn handle_user_prompt(
    state: &mut TuiWorkerState,
    prompt: String,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    let Some(live) = state.active.as_mut() else {
        let code = if state.offline {
            "OFFLINE"
        } else {
            "NO_PROVIDER"
        };
        let msg = state.offline_reason.clone().unwrap_or_else(|| {
            "No live provider active. Run `/provider` to inspect/switch providers or `oms-next init`."
                .to_owned()
        });
        if state.offline {
            send_notice(&state.update_tx, NoticeLevel::Warning, code, &msg).await;
        } else {
            let _ = state
                .update_tx
                .send(InteractiveRuntimeUpdate::Engine(EngineEvent::TurnFailed {
                    session_id: SessionId::initial(),
                    run_id: RunId::initial(),
                    turn_id: TurnId::initial(),
                    code: code.to_owned(),
                    message: collapse_single_line(&msg),
                }))
                .await;
        }
        return false;
    };

    let started = Instant::now();
    let redactor = live.stack.redactor.clone();
    let sid = live.stack.session_id;
    let metrics = Arc::clone(&live.metrics);
    metrics.reset_for_turn();

    // Wire cooperative `CancelSignal` so shutdown cancels cleanly without dropping
    // `coordinator.run_turn_cancellable` mid-flight across SQLite commits.
    let (cancel_tx, cancel_signal) = CancelSignal::channel();
    let mut cancel_shutdown_rx = shutdown_rx.clone();
    let cancel_watcher = tokio::spawn(async move {
        wait_for_shutdown(&mut cancel_shutdown_rx).await;
        let _ = cancel_tx.send(true);
    });

    let turn_res = live
        .stack
        .coordinator
        .run_turn_cancellable(&prompt, cancel_signal)
        .await;
    cancel_watcher.abort();

    match turn_res {
        Ok(summary) => {
            wait_for_forwarder_terminal(&metrics, Some(summary.run_id.as_u64())).await;
            let was_lagged = metrics.lagged.swap(false, Ordering::AcqRel);
            let saw_text_len = metrics.saw_text_len_for(summary.turn_id);
            let saw_terminal =
                metrics.last_terminal_run_id.load(Ordering::Acquire) == summary.run_id.as_u64();

            // `M8`: Reconcile missing or lagged text cleanly against `summary.final_text`.
            let clean_final = scrub_with_redactor(&redactor, &summary.final_text);
            let needs_reconcile = !clean_final.is_empty()
                && (saw_text_len == 0 || (was_lagged && saw_text_len < clean_final.len()));

            if needs_reconcile {
                if was_lagged && saw_text_len > 0 {
                    send_notice(
                        &state.update_tx,
                        NoticeLevel::Warning,
                        "STREAM_LAGGED",
                        "Event stream lagged during turn; reconciled complete final response.",
                    )
                    .await;
                }
                let _ = state
                    .update_tx
                    .send(InteractiveRuntimeUpdate::Engine(
                        EngineEvent::AssistantTextDelta {
                            session_id: sid,
                            turn_id: summary.turn_id,
                            delta: clean_final,
                        },
                    ))
                    .await;
                let _ = state
                    .update_tx
                    .send(InteractiveRuntimeUpdate::Engine(
                        EngineEvent::TurnCompleted {
                            session_id: sid,
                            run_id: summary.run_id,
                            turn_id: summary.turn_id,
                            finish_reason: summary.finish_reason,
                        },
                    ))
                    .await;
            } else if !saw_terminal {
                let _ = state
                    .update_tx
                    .send(InteractiveRuntimeUpdate::Engine(
                        EngineEvent::TurnCompleted {
                            session_id: sid,
                            run_id: summary.run_id,
                            turn_id: summary.turn_id,
                            finish_reason: summary.finish_reason,
                        },
                    ))
                    .await;
            }

            let total_tokens = summary
                .usage
                .input_tokens
                .saturating_add(summary.usage.output_tokens);
            let elapsed = started.elapsed().as_secs_f64().max(0.001);
            let est_from_chars = metrics
                .streamed_chars
                .load(Ordering::Relaxed)
                .saturating_add(3)
                / 4;
            let out_tokens = summary.usage.output_tokens.max(est_from_chars);
            #[expect(
                clippy::cast_precision_loss,
                reason = "approximate token rate for display"
            )]
            let tps = (out_tokens > 0).then(|| (out_tokens as f64) / elapsed);
            let _ = state
                .update_tx
                .send(InteractiveRuntimeUpdate::Telemetry {
                    tok_per_sec: tps,
                    context_used_tokens: (total_tokens > 0).then_some(total_tokens),
                })
                .await;
        }
        Err(err) => {
            // `H7`: `oms-runtime` unconditionally emits `EngineEvent::TurnFailed` on error.
            // Wait briefly for the forwarder to deliver it; only synthesize a fallback
            // `TurnFailed` if broadcast lag prevented delivery so `Working…` always clears.
            wait_for_forwarder_terminal(&metrics, None).await;
            let saw_terminal = metrics.last_terminal_run_id.load(Ordering::Acquire) != 0;
            if !saw_terminal {
                let msg = scrub_with_redactor(&redactor, &err.to_string());
                let _ = state
                    .update_tx
                    .send(InteractiveRuntimeUpdate::Engine(EngineEvent::TurnFailed {
                        session_id: sid,
                        run_id: RunId::initial(),
                        turn_id: TurnId::initial(),
                        code: "TURN_ERROR".to_owned(),
                        message: msg,
                    }))
                    .await;
            }
        }
    }

    *shutdown_rx.borrow()
}

/// Returns `true` if shutdown was signaled while executing a runtime slash command.
async fn handle_runtime_command(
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
        "/model" => handle_model_command(state, arg, shutdown_rx).await,
        "/provider" | "/providers" => handle_provider_command(state, arg, shutdown_rx).await,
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
        "/mode" => handle_mode_command(state, arg, shutdown_rx).await,
        "/plan" => {
            let current_mode = active_mode(state);
            let next_mode = if current_mode == ExecutionModeChoice::Plan {
                ExecutionModeChoice::Normal
            } else {
                ExecutionModeChoice::Plan
            };
            switch_mode(state, next_mode, shutdown_rx).await
        }
        "/goal" => handle_goal_command(state, arg, shutdown_rx).await,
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

/// `C4`: Persist ONLY `.theme` and `.composer_shape` back to the exact active config path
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
            "Applied UI theme/shape in memory, but cannot resolve config path (HOME / XDG_CONFIG_HOME unset).",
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

    // `H31`: `/model <effort>` (including routed `Shift+Tab`) updates `thinking_effort_override`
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

    let prev_kind = state
        .active
        .as_ref()
        .map(|live| live.stack.provider_spec.kind)
        .or_else(|| {
            state
                .opts
                .provider_override
                .as_deref()
                .and_then(ProviderKind::parse)
        });

    // `M14`: When the active provider is OpenRouter (whose model IDs routinely carry vendor
    // prefixes like `anthropic/claude-sonnet-4`), preserve distinct vendor prefixes and strip
    // ONLY a matching `openrouter/` outer prefix.
    let explicit_for_parse =
        (prev_kind == Some(ProviderKind::OpenRouter)).then_some(ProviderKind::OpenRouter);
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
        if prev_kind != Some(kind) {
            next_opts.endpoint_override = None;
            next_cfg.endpoint_override = None;
        }
        next_opts.provider_override = Some(kind.as_str().to_owned());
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
    let prev_kind = state
        .active
        .as_ref()
        .map(|live| live.stack.provider_spec.kind)
        .or_else(|| {
            state
                .opts
                .provider_override
                .as_deref()
                .and_then(ProviderKind::parse)
        });
    if prev_kind != Some(kind) {
        next_opts.endpoint_override = None;
        next_cfg.endpoint_override = None;
    }
    next_opts.provider_override = Some(kind.as_str().to_owned());
    next_opts.model_override = Some(kind.default_model().to_owned());

    hot_swap_stack(state, next_cfg, next_opts, None, "PROVIDER", shutdown_rx).await
}

async fn handle_tools_command(state: &TuiWorkerState) {
    let active_tools = match &state.active {
        Some(live) => {
            if live.stack.active_tool_ids.is_empty() {
                "Active tools (0): none".to_owned()
            } else {
                format!(
                    "Active tools ({}): {}",
                    live.stack.active_tool_ids.len(),
                    live.stack.active_tool_ids.join(", ")
                )
            }
        }
        None => "Active tools: none (no live runtime stack)".to_owned(),
    };
    send_notice(
        &state.update_tx,
        NoticeLevel::Warning,
        "TOOLS",
        &active_tools,
    )
    .await;

    let tool_entries: Vec<_> = all_module_entries()
        .into_iter()
        .filter(|entry| entry.slot == ModuleSlot::Tool)
        .collect();
    let compiled: Vec<&str> = tool_entries
        .iter()
        .filter(|entry| entry.compiled)
        .map(|entry| entry.short_name)
        .collect();
    let dynamic_only: Vec<&str> = tool_entries
        .iter()
        .filter(|entry| !entry.compiled)
        .filter_map(|entry| entry.store_module_id)
        .collect();

    send_notice(
        &state.update_tx,
        NoticeLevel::Warning,
        "TOOLS",
        &format!(
            "Compiled static ({}/{}): {}",
            compiled.len(),
            tool_entries.len(),
            if compiled.is_empty() {
                "none".to_owned()
            } else {
                compiled.join(", ")
            }
        ),
    )
    .await;

    if !dynamic_only.is_empty() {
        send_notice(
            &state.update_tx,
            NoticeLevel::Warning,
            "TOOLS",
            &format!(
                "Store-loadable without recompile: {}",
                dynamic_only.join(", ")
            ),
        )
        .await;
    }

    if let Some(live) = &state.active {
        if !live.stack.skipped_notices.is_empty() {
            send_notice(
                &state.update_tx,
                NoticeLevel::Warning,
                "TOOLS",
                &format!("Notices: {}", live.stack.skipped_notices.join(" · ")),
            )
            .await;
        }
    }
}

async fn handle_memory_command(state: &TuiWorkerState, arg: &str) {
    let mem_choice = state.opts.memory_override.unwrap_or(state.cfg.memory);
    let query = (!arg.is_empty()).then_some(arg);
    let scope = state.active.as_ref().map_or_else(
        || {
            resolve_workspace_policy(
                &state.opts.workspace,
                &state.opts.data_dir,
                state.opts.explicit_data_dir,
            )
            .map_or(ExecutionContextScope::UserGlobal, |(scope, _)| scope)
        },
        |live| live.stack.coordinator.context_scope().clone(),
    );

    match query_memory_status_and_recall(&state.opts.data_dir, mem_choice, &scope, query, 5) {
        Ok(report) => {
            for line in format_memory_report(&report, query) {
                send_notice(&state.update_tx, NoticeLevel::Warning, "MEMORY", &line).await;
            }
        }
        Err(err) => {
            send_notice(&state.update_tx, NoticeLevel::Warning, "MEMORY", &err).await;
        }
    }
}

async fn handle_beads_command(state: &TuiWorkerState) {
    match inspect_beads_summary(&state.opts.workspace) {
        Ok(report) => {
            if !report.compiled {
                if let Some(hint) = report.hint {
                    send_multiline_notice(&state.update_tx, NoticeLevel::Warning, "BEADS", &hint)
                        .await;
                    return;
                }
            }
            for line in format_beads_report(&report) {
                send_notice(&state.update_tx, NoticeLevel::Warning, "BEADS", &line).await;
            }
        }
        Err(err) => {
            send_notice(&state.update_tx, NoticeLevel::Warning, "BEADS", &err).await;
        }
    }
}

async fn handle_board_command(state: &TuiWorkerState) {
    match inspect_board_summary(&state.opts.data_dir) {
        Ok(report) => {
            if !report.compiled {
                if let Some(hint) = report.hint {
                    send_multiline_notice(&state.update_tx, NoticeLevel::Warning, "BOARD", &hint)
                        .await;
                    return;
                }
            }
            for line in format_board_report(&report) {
                send_notice(&state.update_tx, NoticeLevel::Warning, "BOARD", &line).await;
            }
        }
        Err(err) => {
            send_notice(&state.update_tx, NoticeLevel::Warning, "BOARD", &err).await;
        }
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

    switch_mode(state, next_mode, shutdown_rx).await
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

/// `L1`: Set or clear the active session goal, hot-rebuilding the live stack so the goal is
/// injected cleanly into `system_instructions`.
async fn handle_goal_command(
    state: &mut TuiWorkerState,
    arg: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    if arg.is_empty() {
        let msg = match &state.current_goal {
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
    next_opts.goal_override = next_goal.clone();
    state.current_goal.clone_from(&next_goal);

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
        if !shutdown {
            let msg = match &state.current_goal {
                Some(goal) => format!("Active session goal applied to runtime context: {goal}"),
                None => "Cleared active session goal from runtime context.".to_owned(),
            };
            send_notice(&state.update_tx, NoticeLevel::Warning, "GOAL", &msg).await;
        }
        return shutdown;
    }

    state.opts = next_opts;
    let msg = match &state.current_goal {
        Some(goal) => format!("Session goal set: {goal}"),
        None => "Cleared active session goal.".to_owned(),
    };
    send_notice(&state.update_tx, NoticeLevel::Warning, "GOAL", &msg).await;
    false
}

/// `H27`: Run Verus-verified `SessionCoordinator::compact_session` and report exact token/message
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

/// `H32`: Execute a read-only, non-persisted `/btw <question>` side query via
/// `SessionCoordinator::run_side_question` without touching transcript, continuation, or retention.
async fn handle_btw_command(
    state: &TuiWorkerState,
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

    let Some(live) = state.active.as_ref() else {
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

fn format_kernel_summary(
    linked_kernels: usize,
    compiled_modules: usize,
    total_modules: usize,
) -> String {
    format!(
        "Verus Kernels: 8 ecosystem kernels ({TOTAL_VERUS_PROOFS} proofs; {linked_kernels} linked in this binary) · Modules: {compiled_modules}/{total_modules} compiled"
    )
}

async fn handle_doctor_command(state: &TuiWorkerState) {
    let entries = all_module_entries();
    let compiled = compiled_module_features();
    let statuses = discover_provider_statuses(state.opts.oms_agent_dir.as_deref());
    let ready_providers = statuses
        .iter()
        .filter(|status| status.compiled && status.configured)
        .count();

    let linked_kernels = 4usize
        + usize::from(cfg!(feature = "tool-board")) * 2
        + usize::from(cfg!(feature = "memory-mnemopi"))
        + usize::from(cfg!(feature = "middleware-core") || cfg!(feature = "tool-desktop"));

    send_notice(
        &state.update_tx,
        NoticeLevel::Warning,
        "DOCTOR",
        &format_kernel_summary(linked_kernels, compiled.len(), entries.len()),
    )
    .await;

    let (prov_info, tools_info, mem_obs_info, sess_info) = match &state.active {
        Some(live) => (
            format!(
                "{} ({}/{})",
                live.stack.provider_spec.display_name,
                live.stack.provider_spec.provider_id,
                live.stack.provider_spec.model_id
            ),
            format!("{} active", live.stack.active_tool_ids.len()),
            format!(
                "memory={} · observer={} · mode={}",
                live.stack.memory_label,
                live.stack.observer_label,
                live.stack.mode.as_str()
            ),
            format!(
                "session=#{} · branch=#{} · rev={}",
                live.stack.session_id.as_u64(),
                live.stack.branch_id.as_u64(),
                live.stack.coordinator.observed_rev()
            ),
        ),
        None => (
            format!(
                "none ({})",
                if state.offline {
                    OFFLINE_MODEL_LABEL
                } else {
                    "lean core"
                }
            ),
            "0 active".to_owned(),
            format!(
                "memory={} · observer={} · mode={}",
                state
                    .opts
                    .memory_override
                    .unwrap_or(state.cfg.memory)
                    .as_str(),
                state
                    .opts
                    .observer_override
                    .unwrap_or(state.cfg.observer)
                    .as_str(),
                active_mode(state).as_str()
            ),
            "session=none".to_owned(),
        ),
    };

    send_notice(
        &state.update_tx,
        NoticeLevel::Warning,
        "DOCTOR",
        &format!("Provider: {prov_info} ({ready_providers}/9 ready) · Tools: {tools_info}"),
    )
    .await;

    send_notice(
        &state.update_tx,
        NoticeLevel::Warning,
        "DOCTOR",
        &format!("{mem_obs_info} · {sess_info}"),
    )
    .await;
}

async fn handle_status_command(state: &TuiWorkerState) {
    let goal_part = state
        .current_goal
        .as_deref()
        .map_or_default(|goal| format!(" · goal={goal}"));

    let summary = match &state.active {
        Some(live) => format!(
            "Session #{} (branch #{}, lease #{}) · {} ({}/{}) · effort={} · mode={} · memory={} · observer={} · tools={}{}",
            live.stack.session_id.as_u64(),
            live.stack.branch_id.as_u64(),
            live.stack.coordinator.writer_lease_epoch().as_u64(),
            live.stack.provider_spec.display_name,
            live.stack.provider_spec.provider_id,
            live.stack.provider_spec.model_id,
            state.current_effort.as_str(),
            live.stack.mode.as_str(),
            live.stack.memory_label,
            live.stack.observer_label,
            live.stack.active_tool_ids.len(),
            goal_part
        ),
        None => format!(
            "No live session ({}) · effort={} · mode={} · workspace={} · data_dir={}{}",
            if state.offline {
                OFFLINE_MODEL_LABEL
            } else {
                LEAN_CORE_MODEL_LABEL
            },
            state.current_effort.as_str(),
            active_mode(state).as_str(),
            state.opts.workspace.display(),
            state.opts.data_dir.display(),
            goal_part
        ),
    };

    send_notice(&state.update_tx, NoticeLevel::Warning, "STATUS", &summary).await;
}

/// Tear down the active observer + confined tool host + coordinator cleanly, rebuild
/// `ActiveRuntimeStack` with updated options, update top powerline chrome LIVE, and post a
/// confirmation notice (`H26`, `L5`).
/// Returns `true` if shutdown was signaled while rebuilding.
#[expect(
    clippy::let_underscore_must_use,
    reason = "a closed UI receiver means the session is shutting down"
)]
async fn hot_swap_stack(
    state: &mut TuiWorkerState,
    next_cfg: OmsNextConfig,
    mut next_opts: RuntimeLaunchOptions,
    explicit_effort: Option<ThinkingEffort>,
    notice_code: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    let had_previous = state.active.is_some();
    let prev_cfg = state.cfg.clone();
    let mut prev_opts = state.opts.clone();
    if let Some(live) = &state.active {
        let sid = live.stack.session_id.as_u64();
        let bid = live.stack.branch_id.as_u64();
        next_opts.session_id = Some(sid);
        next_opts.branch_id = Some(bid);
        prev_opts.session_id = Some(sid);
        prev_opts.branch_id = Some(bid);
    }

    // 1. Shut down observer + confined tool host cleanly BEFORE launching the new stack.
    teardown_live_stack(state.active.take(), Some(&state.update_tx)).await;

    // 2. Build the new live runtime stack (interruptible on shutdown).
    let build_res = tokio::select! {
        biased;
        () = wait_for_shutdown(shutdown_rx) => return true,
        res = Box::pin(launch_live_stack(
            &next_cfg,
            &next_opts,
            Arc::clone(&state.approval_impl),
            state.update_tx.clone(),
        )) => res,
    };

    match build_res {
        Ok(new_live) => {
            let effort = explicit_effort
                .or_else(|| ThinkingEffort::parse(&new_live.stack.provider_spec.thinking_effort))
                .or_else(|| ThinkingEffort::parse(&next_cfg.thinking_effort))
                .unwrap_or(state.current_effort);
            let display_name = new_live.stack.provider_spec.display_name.clone();
            let provider_id = new_live.stack.provider_spec.provider_id.clone();
            let model_id = new_live.stack.provider_spec.model_id.clone();
            let ctx_win = new_live.stack.provider_spec.context_window_tokens.max(1);
            let mode = new_live.stack.mode;
            let skipped = new_live.stack.skipped_notices.clone();

            state.cfg = next_cfg;
            state.opts = next_opts;
            state.current_effort = effort;
            state.offline = false;
            state.offline_reason = None;
            state.active = Some(new_live);

            let _ = state
                .update_tx
                .send(InteractiveRuntimeUpdate::ChromeUpdate {
                    model_label: Some(display_name.clone()),
                    thinking_effort: Some(effort),
                    context_window_tokens: Some(ctx_win),
                    status_label: Some(format!("Ready ({})", mode.as_str())),
                })
                .await;

            send_notice(
                &state.update_tx,
                NoticeLevel::Warning,
                notice_code,
                &format!(
                    "Active runtime switched: {display_name} ({provider_id}/{model_id}) · effort={} · mode={}",
                    effort.as_str(),
                    mode.as_str()
                ),
            )
            .await;

            if !skipped.is_empty() {
                send_notice(
                    &state.update_tx,
                    NoticeLevel::Warning,
                    "STARTUP",
                    &skipped.join(" · "),
                )
                .await;
            }
            false
        }
        Err(err) => {
            send_notice(
                &state.update_tx,
                NoticeLevel::Error,
                notice_code,
                &format!("Switch failed: {err}"),
            )
            .await;

            // Attempt clean restoration of the previous stack so the operator is never left stranded.
            if had_previous {
                let restore_res = tokio::select! {
                    biased;
                    () = wait_for_shutdown(shutdown_rx) => return true,
                    res = Box::pin(launch_live_stack(
                        &prev_cfg,
                        &prev_opts,
                        Arc::clone(&state.approval_impl),
                        state.update_tx.clone(),
                    )) => res,
                };
                if let Ok(restored) = restore_res {
                    let display_name = restored.stack.provider_spec.display_name.clone();
                    let ctx_win = restored.stack.provider_spec.context_window_tokens.max(1);
                    let mode = restored.stack.mode;
                    state.active = Some(restored);
                    let _ = state
                        .update_tx
                        .send(InteractiveRuntimeUpdate::ChromeUpdate {
                            model_label: Some(display_name.clone()),
                            thinking_effort: Some(state.current_effort),
                            context_window_tokens: Some(ctx_win),
                            status_label: Some(format!("Ready ({})", mode.as_str())),
                        })
                        .await;
                    send_notice(
                        &state.update_tx,
                        NoticeLevel::Warning,
                        notice_code,
                        &format!("Restored previous runtime ({display_name})."),
                    )
                    .await;
                    return false;
                }
            }

            state.offline_reason = Some(err);
            let fallback_lbl = if state.offline {
                OFFLINE_MODEL_LABEL
            } else {
                LEAN_CORE_MODEL_LABEL
            };
            let _ = state
                .update_tx
                .send(InteractiveRuntimeUpdate::ChromeUpdate {
                    model_label: Some(fallback_lbl.to_owned()),
                    thinking_effort: None,
                    context_window_tokens: None,
                    status_label: Some(fallback_lbl.to_owned()),
                })
                .await;
            false
        }
    }
}

fn active_mode(state: &TuiWorkerState) -> ExecutionModeChoice {
    state.active.as_ref().map_or_else(
        || state.opts.mode_override.unwrap_or(state.cfg.mode),
        |live| live.stack.mode,
    )
}

fn collapse_single_line(raw: &str) -> String {
    raw.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" | ")
}

#[expect(
    clippy::let_underscore_must_use,
    reason = "a closed UI receiver means the session is shutting down"
)]
async fn send_notice(
    tx: &mpsc::Sender<InteractiveRuntimeUpdate>,
    level: NoticeLevel,
    code: &str,
    message: &str,
) {
    let _ = tx
        .send(InteractiveRuntimeUpdate::Notice {
            level,
            code: code.to_owned(),
            message: collapse_single_line(message),
        })
        .await;
}

#[expect(
    clippy::let_underscore_must_use,
    reason = "a closed UI receiver means the session is shutting down"
)]
async fn send_multiline_notice(
    tx: &mpsc::Sender<InteractiveRuntimeUpdate>,
    level: NoticeLevel,
    code: &str,
    message: &str,
) {
    let mut sent_any = false;
    for line in message
        .lines()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        sent_any = true;
        let _ = tx
            .send(InteractiveRuntimeUpdate::Notice {
                level,
                code: code.to_owned(),
                message: line.to_owned(),
            })
            .await;
    }
    if !sent_any {
        send_notice(tx, level, code, message).await;
    }
}

fn format_memory_report(report: &MemoryInspectionReport, query: Option<&str>) -> Vec<String> {
    let mut lines = Vec::new();
    let status = if !report.compiled {
        "not compiled"
    } else if report.initialized {
        "initialized"
    } else {
        "uninitialized"
    };

    let mut header = format!(
        "backend={} · status={status} · scope={} · entries={}",
        report.backend, report.scope_label, report.entry_count
    );
    if report.notes_count > 0 {
        header.push_str(" · notes=");
        header.push_str(&report.notes_count.to_string());
    }
    if report.fts_total_count > 0 {
        header.push_str(" · fts_total=");
        header.push_str(&report.fts_total_count.to_string());
    }
    if let Some(path) = &report.db_path {
        header.push_str(" · db=");
        header.push_str(path);
    }
    if let Some(text) = query {
        header.push_str(" · query=\"");
        header.push_str(text);
        header.push('"');
    }
    lines.push(header);

    if let Some(hint) = &report.hint {
        lines.push(collapse_single_line(hint));
    }

    if report.hits.is_empty() {
        if query.is_some() {
            lines.push("No memory matches found in active scope.".to_owned());
        }
    } else {
        for (idx, item) in report.hits.iter().take(5).enumerate() {
            let text = item
                .get("content")
                .or_else(|| item.get("summary"))
                .or_else(|| item.get("text"))
                .and_then(Value::as_str)
                .map_or_else(|| item.to_string(), collapse_single_line);
            let preview: String = text.chars().take(120).collect();
            if let Some(key) = item.get("key").and_then(Value::as_str) {
                lines.push(format!("[{}] {key}: {preview}", idx + 1));
            } else {
                lines.push(format!("[{}] {preview}", idx + 1));
            }
        }
    }

    lines
}

fn format_beads_report(report: &BeadsSummaryReport) -> Vec<String> {
    let mut lines = Vec::new();
    if !report.initialized {
        lines.push(report.hint.as_deref().map_or_else(
            || "Beads DAG not initialized in workspace yet.".to_owned(),
            collapse_single_line,
        ));
        return lines;
    }

    lines.push(format!(
        "Beads DAG · ready={} · open={} · in_progress={} · blocked={} · closed={} · total={}",
        report.ready_count,
        report.open,
        report.in_progress,
        report.blocked,
        report.closed,
        report.total
    ));

    for item in report.ready_preview.iter().take(5) {
        if let Some(summary) = item.as_str() {
            lines.push(format!("• {summary}"));
        } else {
            let id = item.get("id").and_then(Value::as_str).unwrap_or("bead");
            let title = item.get("title").and_then(Value::as_str).unwrap_or("");
            let status = item
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("ready");
            lines.push(format!("• [{id}] ({status}) {title}"));
        }
    }

    lines
}

fn format_board_report(report: &BoardSummaryReport) -> Vec<String> {
    if !report.initialized {
        return vec![report.hint.as_deref().map_or_else(
            || format!("Governed Board not initialized yet ({}).", report.db_path),
            collapse_single_line,
        )];
    }

    vec![format!(
        "Board · halted={} · watermark={} · active_dibs={} · threads={} · posts={} · db={}",
        report.halted,
        report.watermark_clock,
        report.active_dibs_count,
        report.thread_count,
        report.post_count,
        report.db_path
    )]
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_notice_uses_the_same_proof_total_as_the_doctor_command() {
        assert_eq!(
            format_kernel_summary(4, 1, 24),
            format!(
                "Verus Kernels: 8 ecosystem kernels ({TOTAL_VERUS_PROOFS} proofs; 4 linked in this binary) · Modules: 1/24 compiled"
            )
        );
    }
}
