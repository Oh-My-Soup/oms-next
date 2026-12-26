//! Runs one `session/prompt` turn and streams its events to the client.

use std::{
    collections::BTreeMap,
    pin::pin,
    sync::{Arc, PoisonError, atomic::Ordering},
};

use oms_contracts::{EngineEvent, ProviderFinishReason, RunId, SessionId, TurnId};
use oms_frontend_acp::{
    AcpError, AcpPromptUsage, PromptParams, PromptResult, finish_reason_to_stop_reason,
};
use oms_runtime::{RuntimeError, TurnSummary};
use oms_sdk::CancelSignal;
use oms_security_runtime::StreamingLiteralRedactor;
use tokio::sync::{broadcast, mpsc, oneshot};

use super::{
    AcpSessionMeta, LiveAcpSession, event_scrub::scrub_engine_event, steering::ActiveSteeringGuard,
};
use crate::runtime_stack::scrub_with_redactor;

/// RAII guard clearing the per-session cooperative cancel sender when `prompt` returns.
struct CancelSlotGuard {
    meta: Arc<AcpSessionMeta>,
}

impl Drop for CancelSlotGuard {
    fn drop(&mut self) {
        let mut slot = self
            .meta
            .cancel_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *slot = None;
    }
}

/// Selects and redacts the events of one turn, and records what the client got.
///
/// Filters strictly by the active turn's `run_id`, buffers `TurnCompleted`
/// until `run_turn_cancellable` finishes so any lagged/missing `summary.final_text` is
/// emitted BEFORE `TurnCompleted`, and tracks per-turn streamed byte counts.
struct TurnEventFilter {
    session_id: SessionId,
    redactor: StreamingLiteralRedactor,
    observed_run_id: Option<RunId>,
    observed_turn_id: Option<TurnId>,
    saw_text_by_turn: BTreeMap<u64, usize>,
    lagged: bool,
    buffered_turn_completed: Option<EngineEvent>,
    saw_turn_failed: bool,
}

impl TurnEventFilter {
    fn new(session_id: SessionId, redactor: StreamingLiteralRedactor) -> Self {
        Self {
            session_id,
            redactor,
            observed_run_id: None,
            observed_turn_id: None,
            saw_text_by_turn: BTreeMap::new(),
            lagged: false,
            buffered_turn_completed: None,
            saw_turn_failed: false,
        }
    }

    /// Whether the run is known, or its start may have been lost because of lag.
    const fn has_run(&self) -> bool {
        self.observed_run_id.is_some() || self.lagged
    }

    fn is_current_run(&self, session_id: SessionId, run_id: RunId) -> bool {
        session_id == self.session_id
            && match self.observed_run_id {
                Some(observed) => observed == run_id,
                None => self.lagged,
            }
    }

    /// Returns the redacted event if the client should get it now.
    fn accept(&mut self, event: EngineEvent) -> Option<EngineEvent> {
        match event {
            EngineEvent::SessionReady { .. } => return None,
            EngineEvent::TurnStarted {
                session_id,
                run_id,
                turn_id,
            } => {
                if session_id != self.session_id
                    || *self.observed_run_id.get_or_insert(run_id) != run_id
                {
                    return None;
                }
                self.observed_turn_id = Some(turn_id);
            }
            EngineEvent::AssistantReasoningDelta {
                session_id,
                run_id,
                turn_id,
                ..
            } => {
                if !self.is_current_run(session_id, run_id) {
                    return None;
                }
                self.observed_turn_id = Some(turn_id);
            }
            EngineEvent::AssistantTextDelta {
                session_id,
                turn_id,
                ref delta,
            } => {
                if session_id != self.session_id || !self.has_run() {
                    return None;
                }
                self.observed_turn_id = Some(turn_id);
                if !delta.is_empty() {
                    let entry = self.saw_text_by_turn.entry(turn_id.as_u64()).or_insert(0);
                    *entry = entry.saturating_add(delta.len());
                }
            }
            EngineEvent::TurnCompleted {
                session_id,
                run_id,
                turn_id,
                ..
            } => {
                if self.is_current_run(session_id, run_id) {
                    self.observed_run_id = Some(run_id);
                    self.observed_turn_id = Some(turn_id);
                    self.buffered_turn_completed = Some(event);
                }
                return None;
            }
            EngineEvent::TurnFailed {
                session_id,
                run_id,
                turn_id,
                ..
            } => {
                if !self.is_current_run(session_id, run_id) {
                    return None;
                }
                self.observed_run_id = Some(run_id);
                self.observed_turn_id = Some(turn_id);
                self.saw_turn_failed = true;
            }
            EngineEvent::ToolCallStatus { session_id, .. }
            | EngineEvent::ToolCallFinished { session_id, .. } => {
                if session_id != self.session_id || !self.has_run() {
                    return None;
                }
            }
            _ => {
                if !self.has_run() {
                    return None;
                }
            }
        }
        Some(scrub_engine_event(&self.redactor, event))
    }
}

/// Forward the events of the turn to `client` until `done` fires and no event is left.
async fn forward_turn_events(
    mut events: broadcast::Receiver<EngineEvent>,
    mut done: oneshot::Receiver<()>,
    client: mpsc::Sender<EngineEvent>,
    mut filter: TurnEventFilter,
) -> TurnEventFilter {
    loop {
        tokio::select! {
            biased;
            received = events.recv() => match received {
                Ok(event) => {
                    if let Some(clean) = filter.accept(event) {
                        if client.send(clean).await.is_err() {
                            return filter;
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => filter.lagged = true,
                Err(broadcast::error::RecvError::Closed) => return filter,
            },
            _ = &mut done => break,
        }
    }
    loop {
        match events.try_recv() {
            Ok(event) => {
                if let Some(clean) = filter.accept(event) {
                    if client.send(clean).await.is_err() {
                        return filter;
                    }
                }
            }
            Err(broadcast::error::TryRecvError::Lagged(_)) => filter.lagged = true,
            Err(broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed) => {
                return filter;
            }
        }
    }
}

#[expect(
    clippy::let_underscore_must_use,
    reason = "a closed receiver means the client is gone"
)]
async fn send_event(event_tx: &mpsc::Sender<EngineEvent>, event: EngineEvent) {
    let _ = event_tx.send(event).await;
}

/// Claim & submit the next pending steering item via Verus-verified `SteeringQueue`, and
/// put its text in front of `prompt_text`.
fn claim_steering_note(
    meta: &Arc<AcpSessionMeta>,
    prompt_text: String,
) -> Result<(ActiveSteeringGuard, String), AcpError> {
    let claimed = {
        let mut st = meta.steering.lock().unwrap_or_else(PoisonError::into_inner);
        st.claim_and_submit_next()?
    };
    let guard = ActiveSteeringGuard::new(Arc::clone(meta), claimed.as_ref().map(|(id, _)| *id));
    let text = match claimed {
        None => prompt_text,
        Some((_, note)) if prompt_text.is_empty() => format!("[steering] {note}"),
        Some((_, note)) => format!("[steering] {note}\n\n{prompt_text}"),
    };
    Ok((guard, text))
}

/// Run the prompt of `params` as one turn of `session` and send its events to `event_tx`.
pub(super) async fn run_prompt(
    session: &LiveAcpSession,
    params: &PromptParams,
    event_tx: &mpsc::Sender<EngineEvent>,
) -> Result<PromptResult, AcpError> {
    let prompt_text = params.combined_text();

    // Acquire exclusive turn execution lock BEFORE subscribing to broadcast events or
    // claiming steering items so turns are strictly serialized with zero cross-turn leaks.
    let mut guard = session.stack.lock().await;
    let Some(stack) = guard.as_mut() else {
        return Err(AcpError::SessionNotFound(session.meta.session_id.clone()));
    };
    let redactor = stack.redactor.clone();
    let sid = stack.session_id;

    let (mut steering_guard, prompt_text) = claim_steering_note(&session.meta, prompt_text)?;

    // Create fresh cooperative `CancelSignal::channel()` and publish its trigger
    // in the lock-free `cancel_slot` so concurrent `session/cancel` cancels cleanly.
    let (cancel_tx, cancel_signal) = CancelSignal::channel();
    {
        let mut slot = session
            .meta
            .cancel_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *slot = Some(cancel_tx);
    }
    let cancel_guard = CancelSlotGuard {
        meta: Arc::clone(&session.meta),
    };

    // Subscribe AFTER acquiring `stack` mutex and BEFORE starting `run_turn_cancellable`.
    let (done_tx, done_rx) = oneshot::channel::<()>();
    let event_task = tokio::spawn(forward_turn_events(
        stack.coordinator.subscribe_events(),
        done_rx,
        event_tx.clone(),
        TurnEventFilter::new(sid, redactor.clone()),
    ));

    // Always await `run_turn_cancellable` to completion. A dropped turn cannot record how its tool
    // calls ended.
    steering_guard.turn_starts();
    let turn_res = {
        let mut turn = pin!(stack.run_turn(&prompt_text, cancel_signal));
        tokio::select! {
            biased;
            result = &mut turn => result,
            () = event_tx.closed() => {
                // The client is gone. Without it nobody sees or stops what the turn does next.
                session.meta.cancel_turn();
                turn.await
            }
        }
    };
    // A steering note that the session already has must not return to the queue.
    steering_guard.turn_ended(stack.coordinator.last_user_message_state());

    session.meta.lease_epoch.store(
        stack.coordinator.writer_lease_epoch().as_u64(),
        Ordering::Release,
    );
    drop(cancel_guard);

    #[expect(
        clippy::let_underscore_must_use,
        reason = "a closed receiver means the forwarder already exited"
    )]
    let _ = done_tx.send(());
    let forwarded = event_task.await.unwrap_or_else(|_| {
        let mut unknown = TurnEventFilter::new(sid, redactor);
        unknown.lagged = true;
        unknown
    });

    match turn_res {
        Ok(summary) => Ok(finish_turn(&session.meta, forwarded, &summary, event_tx).await),
        Err(RuntimeError::Cancelled) => {
            Ok(finish_cancelled_turn(&session.meta, &forwarded, event_tx).await)
        }
        Err(err) => {
            if matches!(err, RuntimeError::StaleEpoch(_)) {
                session.meta.is_stale.store(true, Ordering::Release);
            }
            Err(finish_failed_turn(&session.meta, &forwarded, &err.to_string(), event_tx).await)
        }
    }
}

/// Send what the client did not get of a completed turn, then `TurnCompleted`.
async fn finish_turn(
    meta: &AcpSessionMeta,
    forwarded: TurnEventFilter,
    summary: &TurnSummary,
    event_tx: &mpsc::Sender<EngineEvent>,
) -> PromptResult {
    let session_id = forwarded.session_id;
    let run_id = summary.run_id.as_u64();
    let turn_id = summary.turn_id.as_u64();
    meta.last_run_id.store(run_id, Ordering::Release);
    meta.last_turn_id.store(turn_id, Ordering::Release);
    {
        let mut usage_map = meta
            .prompt_usage
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if usage_map.len() >= 32 {
            if let Some(oldest) = usage_map.keys().next().copied() {
                usage_map.remove(&oldest);
            }
        }
        let telemetry = AcpPromptUsage::from_token_usage(summary.usage, None);
        usage_map.insert((run_id, turn_id), telemetry);
    }

    // Emit any lagged/missing `summary.final_text` BEFORE emitting `TurnCompleted`.
    let clean_final = scrub_with_redactor(&forwarded.redactor, &summary.final_text);
    let saw_len = forwarded
        .saw_text_by_turn
        .get(&turn_id)
        .copied()
        .unwrap_or(0);
    let needs_reconcile = !clean_final.is_empty()
        && (saw_len == 0 || (forwarded.lagged && saw_len < clean_final.len()));
    if needs_reconcile {
        if forwarded.lagged && saw_len > 0 {
            send_event(
                event_tx,
                EngineEvent::Warning {
                    code: "STREAM_LAGGED".to_owned(),
                    message: "Event stream lagged; reconciled final response before TurnCompleted."
                        .to_owned(),
                },
            )
            .await;
        }
        send_event(
            event_tx,
            EngineEvent::AssistantTextDelta {
                session_id,
                turn_id: summary.turn_id,
                delta: clean_final,
            },
        )
        .await;
    }

    let terminal_event = forwarded
        .buffered_turn_completed
        .unwrap_or(EngineEvent::TurnCompleted {
            session_id,
            run_id: summary.run_id,
            turn_id: summary.turn_id,
            finish_reason: summary.finish_reason,
        });
    send_event(event_tx, terminal_event).await;

    PromptResult {
        stop_reason: finish_reason_to_stop_reason(summary.finish_reason).to_owned(),
        run_id,
        turn_id,
    }
}

/// The run and turn that `forwarded` saw, or else the last known ones.
fn observed_ids(meta: &AcpSessionMeta, forwarded: &TurnEventFilter) -> (RunId, TurnId) {
    (
        forwarded
            .observed_run_id
            .unwrap_or_else(|| RunId::new(meta.last_run_id.load(Ordering::Acquire).max(1))),
        forwarded
            .observed_turn_id
            .unwrap_or_else(|| TurnId::new(meta.last_turn_id.load(Ordering::Acquire).max(1))),
    )
}

async fn finish_cancelled_turn(
    meta: &AcpSessionMeta,
    forwarded: &TurnEventFilter,
    event_tx: &mpsc::Sender<EngineEvent>,
) -> PromptResult {
    let (run_id, turn_id) = observed_ids(meta, forwarded);
    meta.last_run_id.store(run_id.as_u64(), Ordering::Release);
    meta.last_turn_id.store(turn_id.as_u64(), Ordering::Release);

    send_event(
        event_tx,
        EngineEvent::TurnCompleted {
            session_id: forwarded.session_id,
            run_id,
            turn_id,
            finish_reason: ProviderFinishReason::Cancelled,
        },
    )
    .await;

    PromptResult {
        stop_reason: "cancelled".to_owned(),
        run_id: run_id.as_u64(),
        turn_id: turn_id.as_u64(),
    }
}

async fn finish_failed_turn(
    meta: &AcpSessionMeta,
    forwarded: &TurnEventFilter,
    error: &str,
    event_tx: &mpsc::Sender<EngineEvent>,
) -> AcpError {
    let clean_msg = scrub_with_redactor(&forwarded.redactor, error);
    if !forwarded.saw_turn_failed {
        let (run_id, turn_id) = observed_ids(meta, forwarded);
        send_event(
            event_tx,
            EngineEvent::TurnFailed {
                session_id: forwarded.session_id,
                run_id,
                turn_id,
                code: "TURN_ERROR".to_owned(),
                message: clean_msg.clone(),
            },
        )
        .await;
    }
    AcpError::Io(clean_msg)
}

#[cfg(test)]
mod tests {
    use oms_security_runtime::ProtectedSecret;

    use super::*;

    const SECRET: &str = "sk-acp-turn-secret-4242";

    fn filter() -> TurnEventFilter {
        let redactor = StreamingLiteralRedactor::with_default_limit(vec![ProtectedSecret::new(
            "api_key",
            SECRET.as_bytes().to_vec(),
            b"[REDACTED]".to_vec(),
        )])
        .unwrap();
        TurnEventFilter::new(SessionId::new(7), redactor)
    }

    fn started(session: u64, run: u64) -> EngineEvent {
        EngineEvent::TurnStarted {
            session_id: SessionId::new(session),
            run_id: RunId::new(run),
            turn_id: TurnId::new(1),
        }
    }

    fn completed(run: u64) -> EngineEvent {
        EngineEvent::TurnCompleted {
            session_id: SessionId::new(7),
            run_id: RunId::new(run),
            turn_id: TurnId::new(1),
            finish_reason: ProviderFinishReason::Stop,
        }
    }

    fn text(delta: &str) -> EngineEvent {
        EngineEvent::AssistantTextDelta {
            session_id: SessionId::new(7),
            turn_id: TurnId::new(1),
            delta: delta.to_owned(),
        }
    }

    #[test]
    fn only_the_active_run_reaches_the_client_and_completion_is_held_back() {
        let mut filter = filter();
        assert!(filter.accept(text("late text of an older run")).is_none());
        assert!(filter.accept(started(8, 3)).is_none());
        assert!(filter.accept(started(7, 4)).is_some());
        assert!(filter.accept(started(7, 5)).is_none());

        let Some(EngineEvent::AssistantTextDelta { delta, .. }) = filter.accept(text(SECRET))
        else {
            panic!("text of the active run must be forwarded");
        };
        assert_eq!(delta, "[REDACTED]");
        assert_eq!(filter.saw_text_by_turn.get(&1), Some(&SECRET.len()));

        assert!(filter.accept(completed(5)).is_none());
        assert!(filter.buffered_turn_completed.is_none());
        assert!(filter.accept(completed(4)).is_none());
        assert!(filter.buffered_turn_completed.is_some());
    }

    #[test]
    fn a_lost_start_event_does_not_hide_the_turn() {
        let mut filter = filter();
        filter.lagged = true;
        assert!(filter.accept(text("hello")).is_some());
        assert!(filter.accept(completed(4)).is_none());
        assert_eq!(filter.observed_run_id, Some(RunId::new(4)));
    }
}
