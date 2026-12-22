//! The running session behind the terminal UI: launch, event forwarding, teardown and switching.

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use oms_contracts::{EngineEvent, TurnId};
use oms_frontend_tui::{InteractiveRuntimeUpdate, NoticeLevel, ThinkingEffort};
use oms_runtime::DEFAULT_EVENT_CHANNEL_CAPACITY;
use oms_sdk::TrustedApprovalChannel;
use tokio::{
    sync::{Notify, broadcast, mpsc, watch},
    task::JoinHandle,
};

use super::{
    LEAN_CORE_MODEL_LABEL, OFFLINE_MODEL_LABEL, TuiWorkerState, notices::send_notice,
    wait_for_shutdown,
};
use crate::{
    config::{OmsNextConfig, OmsResult},
    runtime_stack::{ActiveRuntimeStack, RuntimeLaunchOptions, build_runtime_stack},
};

const FORWARDER_SYNC_TIMEOUT: Duration = Duration::from_millis(50);

pub(super) struct TurnForwardMetrics {
    pub(super) lagged: AtomicBool,
    pub(super) streamed_chars: AtomicU64,
    pub(super) last_terminal_run_id: AtomicU64,
    pub(super) saw_text_by_turn: StdMutex<BTreeMap<u64, usize>>,
    pub(super) terminal_notify: Notify,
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

    pub(super) fn reset_for_turn(&self) {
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

    pub(super) fn saw_text_len_for(&self, turn_id: TurnId) -> usize {
        self.saw_text_by_turn
            .lock()
            .ok()
            .and_then(|map| map.get(&turn_id.as_u64()).copied())
            .unwrap_or(0)
    }
}

pub(super) struct LiveStackHandle {
    pub(super) stack: ActiveRuntimeStack,
    pub(super) event_forwarder: JoinHandle<()>,
    pub(super) metrics: Arc<TurnForwardMetrics>,
}

#[expect(
    clippy::let_underscore_must_use,
    reason = "telemetry is advisory; a full or closed UI channel may drop a sample"
)]
pub(super) async fn launch_live_stack(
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

pub(super) async fn teardown_live_stack(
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

pub(super) async fn wait_for_forwarder_terminal(
    metrics: &TurnForwardMetrics,
    expected_run_id: Option<u64>,
) {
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

/// Tear down the active observer + confined tool host + coordinator cleanly, rebuild
/// `ActiveRuntimeStack` with updated options, update top powerline chrome LIVE, and post a
/// confirmation notice (`H26`, `L5`).
/// Returns `true` if shutdown was signaled while rebuilding.
#[expect(
    clippy::let_underscore_must_use,
    reason = "a closed UI receiver means the session is shutting down"
)]
pub(super) async fn hot_swap_stack(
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
