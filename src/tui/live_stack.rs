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
    ))
    .await?;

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

/// Returns what the user should know about the closed session.
pub(super) async fn teardown_live_stack(active: Option<LiveStackHandle>) -> Option<String> {
    let mut live = active?;
    let notices = live.stack.shutdown_gracefully().await.notices();
    drop(live.stack);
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

/// Tear down the active observer + confined tool host + coordinator cleanly, rebuild
/// `ActiveRuntimeStack` with updated options, update top powerline chrome LIVE, and post a
/// confirmation notice.
///
/// `state` changes only if the new stack runs. Otherwise the previous one comes back, or at least
/// its session is kept for the next switch.
///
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
    if let Some(notice) = teardown_live_stack(state.active.take()).await {
        send_notice(&state.update_tx, NoticeLevel::Warning, "SHUTDOWN", &notice).await;
    }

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
                let restored = match restore_res {
                    Ok(restored) => Some(restored),
                    Err(restore_error) => {
                        send_notice(
                            &state.update_tx,
                            NoticeLevel::Error,
                            notice_code,
                            &format!("The previous runtime did not start again: {restore_error}"),
                        )
                        .await;
                        None
                    }
                };
                if let Some(restored) = restored {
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

            state.opts = prev_opts;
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

#[cfg(test)]
#[cfg(feature = "provider-ollama")]
mod tests {
    use std::{fs, path::Path};

    use oms_runtime::AutoApproveTrustedChannel;

    use super::{super::commands::handle_runtime_command, *};
    use crate::config::{MemoryBackendChoice, ObserverChoice, ToolPackPreset};

    /// A session with the model `first` of Ollama in `dir`, which is also the directory of the
    /// catalog.
    async fn running_session(
        dir: &Path,
    ) -> (TuiWorkerState, mpsc::Receiver<InteractiveRuntimeUpdate>) {
        let workspace = dir.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let opts = RuntimeLaunchOptions {
            workspace,
            data_dir: dir.join("data"),
            explicit_data_dir: true,
            session_id: None,
            branch_id: None,
            require_existing_session: false,
            provider_override: Some("ollama".to_owned()),
            model_override: Some("first".to_owned()),
            endpoint_override: Some("http://127.0.0.1:1".to_owned()),
            thinking_effort_override: None,
            tools_override: Some(ToolPackPreset::None),
            memory_override: Some(MemoryBackendChoice::Off),
            observer_override: Some(ObserverChoice::Off),
            mode_override: None,
            goal_override: None,
            auto_approve: true,
            yolo: false,
            explicit_store_modules: Vec::new(),
            oms_agent_dir: Some(dir.to_path_buf()),
        };
        let cfg = OmsNextConfig::default();
        let approval_impl: Arc<dyn TrustedApprovalChannel> = Arc::new(AutoApproveTrustedChannel);
        let (update_tx, updates) = mpsc::channel(1024);
        let live = launch_live_stack(&cfg, &opts, Arc::clone(&approval_impl), update_tx.clone())
            .await
            .unwrap();
        let state = TuiWorkerState {
            cfg,
            config_path: None,
            opts,
            approval_impl,
            update_tx,
            turn_cancel_rx: watch::channel(None).1,
            active: Some(live),
            current_effort: ThinkingEffort::High,
            offline: false,
            offline_reason: None,
        };
        (state, updates)
    }

    /// `OpenAI` runs on the same module as the catalog, but must not get its prompts.
    #[cfg(feature = "provider-openai")]
    #[tokio::test]
    async fn a_switch_to_the_catalog_does_not_lead_to_another_provider() {
        let dir = std::env::temp_dir().join(format!("oms-next-tui-catalog-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("models.yml"),
            "providers:\n  own:\n    baseUrl: http://127.0.0.1:1/v1\n    apiKey: \"sk-own-0123456789\"\n    models:\n      - id: one\n      - id: two\n",
        )
        .unwrap();
        let (mut state, _updates) = running_session(&dir).await;
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
        // The last model does not exist, so the one before stays.
        for (command, model) in [
            ("/provider oms-catalog", "one"),
            ("/model two", "two"),
            ("/model oms-catalog/one", "one"),
            ("/model typo", "one"),
        ] {
            handle_runtime_command(&mut state, command, &mut shutdown_rx).await;
            let spec = &state.active.as_ref().unwrap().stack.provider_spec;
            assert!(spec.from_oms_catalog, "{command}");
            assert_eq!(spec.model_id, model, "{command}");
        }
        teardown_live_stack(state.active.take()).await;
        drop(state);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_failed_switch_keeps_the_session_and_the_goal_in_use() {
        let dir = std::env::temp_dir().join(format!("oms-next-tui-switch-{}", std::process::id()));
        let workspace = dir.join("workspace");
        let (mut state, mut updates) = running_session(&dir).await;
        let session_id = state.active.as_ref().unwrap().stack.session_id;
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);

        // Without the workspace neither the new nor the old runtime starts.
        fs::remove_dir(&workspace).unwrap();
        handle_runtime_command(&mut state, "/goal win", &mut shutdown_rx).await;
        assert!(state.active.is_none());
        assert_eq!(state.opts.goal_override, None);
        while let Ok(update) = updates.try_recv() {
            let text = format!("{update:?}");
            assert!(!text.contains("goal applied"), "{text}");
        }

        fs::create_dir(&workspace).unwrap();
        handle_runtime_command(&mut state, "/model second", &mut shutdown_rx).await;
        let live = state.active.take().unwrap();
        assert_eq!(live.stack.session_id, session_id);
        assert_eq!(live.stack.provider_spec.model_id, "second");
        teardown_live_stack(Some(live)).await;
        drop(state);
        fs::remove_dir_all(&dir).unwrap();
    }
}
