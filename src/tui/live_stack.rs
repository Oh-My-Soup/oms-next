//! The running session behind the terminal UI: launch, event forwarding and teardown.

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use oms_contracts::{EngineEvent, TurnId};
use oms_frontend_tui::InteractiveRuntimeUpdate;
use oms_runtime::DEFAULT_EVENT_CHANNEL_CAPACITY;
use oms_sdk::TrustedApprovalChannel;
use tokio::{
    sync::{Notify, broadcast},
    task::JoinHandle,
};

#[cfg(feature = "mesh")]
use super::swarm::{SwarmDesk, SwarmNews};
use super::ui::Ui;
use crate::{
    config::{OmsNextConfig, OmsResult},
    runtime_stack::{
        ActiveRuntimeStack, Client, MeshKeeper, RuntimeLaunchOptions, StackRole,
        build_runtime_stack,
    },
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
    /// `None` if the swarm did not start.
    #[cfg(feature = "mesh")]
    pub(super) desk: Option<SwarmDesk>,
    #[cfg(feature = "mesh")]
    news: Option<SwarmNews>,
}

pub(super) async fn launch_live_stack(
    cfg: &OmsNextConfig,
    opts: &RuntimeLaunchOptions,
    approval_impl: Arc<dyn TrustedApprovalChannel>,
    ui: Ui,
    mesh: &MeshKeeper,
) -> OmsResult<LiveStackHandle> {
    let (coord_event_tx, mut coord_event_rx) =
        broadcast::channel::<EngineEvent>(DEFAULT_EVENT_CHANNEL_CAPACITY);

    // Do NOT wire an out-of-band `AtomicU64` turn-ID thinking callback.
    // All providers emit `ProviderEvent::ReasoningDelta`, which `SessionCoordinator`
    // redacts and emits as canonical `EngineEvent::AssistantReasoningDelta` bound to
    // the exact `(run_id, turn_id)`.
    let stack = Box::pin(build_runtime_stack(
        cfg,
        opts,
        approval_impl,
        Some(coord_event_tx),
        None,
        StackRole::Main(mesh, Client::TerminalUi),
    ))
    .await?;

    // The interface learns which session is open before it gets anything else about it.
    while let Ok(event) = coord_event_rx.try_recv() {
        ui.send(InteractiveRuntimeUpdate::Engine(event)).await;
    }

    #[cfg(feature = "mesh")]
    let desk = stack
        .swarm
        .as_ref()
        .map(|member| SwarmDesk::new(member.swarm(), ui.clone(), stack.redactor.clone()));
    #[cfg(feature = "mesh")]
    let news = desk.clone().map(SwarmNews::start);

    let metrics = Arc::new(TurnForwardMetrics::new());
    let metrics_for_events = Arc::clone(&metrics);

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
                                ui.send_sample(InteractiveRuntimeUpdate::Telemetry {
                                    tok_per_sec: Some(est_toks / elapsed),
                                    context_used_tokens: None,
                                });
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
                                ui.send_sample(InteractiveRuntimeUpdate::Telemetry {
                                    tok_per_sec: Some(est_toks / elapsed),
                                    context_used_tokens: None,
                                });
                            }
                            None
                        }
                        EngineEvent::TurnCompleted { run_id, .. }
                        | EngineEvent::TurnFailed { run_id, .. } => Some(run_id.as_u64()),
                        _ => None,
                    };

                    if !ui.send(InteractiveRuntimeUpdate::Engine(ev)).await {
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
        #[cfg(feature = "mesh")]
        desk,
        #[cfg(feature = "mesh")]
        news,
    })
}

/// Returns what the user should know about the closed session.
pub(super) async fn teardown_live_stack(active: Option<LiveStackHandle>) -> Option<String> {
    let mut live = active?;
    let notices = live.stack.shutdown_gracefully().await.notices();
    drop(live.stack);
    // The user sees which subagents have ended with it.
    #[cfg(feature = "mesh")]
    if let Some(news) = live.news {
        news.end().await;
    }
    let abort = live.event_forwarder.abort_handle();
    if tokio::time::timeout(Duration::from_secs(2), live.event_forwarder)
        .await
        .is_err()
    {
        abort.abort();
    }
    (!notices.is_empty()).then(|| notices.join(" "))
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
