//! Runs one user prompt as a turn, or the last turn again.

use std::{
    future::pending,
    sync::{Arc, Mutex, PoisonError, atomic::Ordering},
    time::Instant,
};

use oms_contracts::{EngineEvent, RunId, SessionId, TurnId};
use oms_frontend_tui::InteractiveRuntimeUpdate;
use oms_runtime::{ActiveRunHandle, RuntimeError};
use oms_sdk::CancelSignal;
use tokio::sync::watch;

use super::{
    TuiWorkerState, commands::NO_RUNTIME, live_stack::wait_for_forwarder_terminal, ui::single_line,
    wait_for_shutdown,
};
use crate::runtime_stack::scrub_with_redactor;

/// Waits until the user cancels the run that is active at that time.
async fn wait_for_turn_cancel(
    cancel_rx: &mut watch::Receiver<Option<RunId>>,
    active_run: &Mutex<Option<ActiveRunHandle>>,
) {
    while cancel_rx.changed().await.is_ok() {
        let requested = *cancel_rx.borrow_and_update();
        let active = active_run
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .map(|run| run.run_id);
        // A request can arrive after its run ended and the next one started.
        if requested.is_some() && requested == active {
            return;
        }
    }
    pending::<()>().await;
}

/// How the runtime begins the error for a retry in a session without a prompt.
const NOTHING_TO_RETRY: &str = "cannot retry_last_turn";

/// What the model works on in a turn.
pub(super) enum TurnInput {
    Prompt(String),
    /// What the last turn worked on.
    Retry,
}

/// Why the last turn does not run again as it was.
enum RefusedRetry {
    /// The session has no prompt, for example because the first one was never stored.
    NoTurn,
    /// The turn may have changed something already.
    Unsafe { reason: String, prompt: String },
}

/// Run one turn. Returns whether the program is ending.
pub(super) async fn handle_turn(
    state: &mut TuiWorkerState,
    input: TurnInput,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    const CODE: &str = "RETRY";
    let Err(refused) = run_turn(state, input, shutdown_rx).await else {
        return *shutdown_rx.borrow();
    };
    let stored = match refused {
        RefusedRetry::NoTurn => None,
        RefusedRetry::Unsafe { reason, prompt } => {
            let text = format!(
                "The last turn cannot be repeated as it was: {}. Its prompt runs again as a new turn.",
                state.redact(&reason)
            );
            state.ui.info(CODE, text).await;
            Some(prompt)
        }
    };
    // Behind the stored prompt there can be messages of other agents, which the model has read.
    let Some(prompt) = state.last_user_prompt.clone().or(stored) else {
        let text = "There is no previous prompt in this session to retry.";
        state.ui.info(CODE, text).await;
        return *shutdown_rx.borrow();
    };
    handle_user_prompt(state, prompt, shutdown_rx).await
}

/// Run one prompt. Returns whether the program is ending.
pub(super) async fn handle_user_prompt(
    state: &mut TuiWorkerState,
    prompt: String,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    // Only a retry can be refused.
    run_turn(state, TurnInput::Prompt(prompt), shutdown_rx)
        .await
        .ok();
    *shutdown_rx.borrow()
}

/// The runtime refuses a retry before it starts a turn, so the interface has not seen one.
fn refusal(error: &RuntimeError) -> Option<RefusedRetry> {
    match error {
        RuntimeError::RetryRefused { reason, prompt } => Some(RefusedRetry::Unsafe {
            reason: reason.clone(),
            prompt: prompt.clone(),
        }),
        RuntimeError::InvalidArgument(reason) if reason.starts_with(NOTHING_TO_RETRY) => {
            Some(RefusedRetry::NoTurn)
        }
        _ => None,
    }
}

/// Run a turn and show how it goes. The user can cancel it. An error only says that a retry did not
/// start, because the interface shows every other one.
async fn run_turn(
    state: &mut TuiWorkerState,
    input: TurnInput,
    shutdown_rx: &watch::Receiver<bool>,
) -> Result<(), RefusedRetry> {
    let Some(live) = state.active.as_mut() else {
        let reason = state
            .offline_reason
            .clone()
            .unwrap_or_else(|| NO_RUNTIME.to_owned());
        if state.offline {
            state.ui.warning("OFFLINE", reason).await;
        } else {
            state
                .ui
                .send(InteractiveRuntimeUpdate::Engine(EngineEvent::TurnFailed {
                    session_id: SessionId::initial(),
                    run_id: RunId::initial(),
                    turn_id: TurnId::initial(),
                    code: "NO_PROVIDER".to_owned(),
                    message: single_line(&reason),
                }))
                .await;
        }
        return Ok(());
    };

    let started = Instant::now();
    let redactor = live.stack.redactor.clone();
    let sid = live.stack.session_id;
    let metrics = Arc::clone(&live.metrics);
    metrics.reset_for_turn();

    // Wire cooperative `CancelSignal` so `Esc` and shutdown cancel cleanly without dropping
    // the turn mid-flight across SQLite commits.
    let (cancel_tx, cancel_signal) = CancelSignal::channel();
    let mut cancel_shutdown_rx = shutdown_rx.clone();
    let mut turn_cancel_rx = state.turn_cancel_rx.clone();
    turn_cancel_rx.mark_unchanged();
    let active_run = live.stack.coordinator.active_run_tracker();
    let cancel_watcher = tokio::spawn(async move {
        tokio::select! {
            () = wait_for_shutdown(&mut cancel_shutdown_rx) => {}
            () = wait_for_turn_cancel(&mut turn_cancel_rx, &active_run) => {}
        }
        // The turn may have ended in the meantime.
        cancel_tx.send_replace(true);
    });

    let turn_res = match &input {
        TurnInput::Prompt(prompt) => live.stack.run_turn(prompt, cancel_signal).await,
        TurnInput::Retry => {
            let coordinator = &mut live.stack.coordinator;
            coordinator.retry_last_turn_cancellable(cancel_signal).await
        }
    };
    cancel_watcher.abort();
    if matches!(input, TurnInput::Retry) {
        if let Some(refused) = turn_res.as_ref().err().and_then(refusal) {
            return Err(refused);
        }
    }

    match turn_res {
        Ok(summary) => {
            wait_for_forwarder_terminal(&metrics, Some(summary.run_id.as_u64())).await;
            let was_lagged = metrics.lagged.swap(false, Ordering::AcqRel);
            let saw_text_len = metrics.saw_text_len_for(summary.turn_id);
            let saw_terminal =
                metrics.last_terminal_run_id.load(Ordering::Acquire) == summary.run_id.as_u64();

            // Reconcile missing or lagged text cleanly against `summary.final_text`.
            let clean_final = scrub_with_redactor(&redactor, &summary.final_text);
            let needs_reconcile = !clean_final.is_empty()
                && (saw_text_len == 0 || (was_lagged && saw_text_len < clean_final.len()));

            if needs_reconcile {
                if was_lagged && saw_text_len > 0 {
                    state
                        .ui
                        .warning(
                            "STREAM_LAGGED",
                            "The interface was too slow for the stream. This is the complete answer:",
                        )
                        .await;
                }
                state
                    .ui
                    .send(InteractiveRuntimeUpdate::Engine(
                        EngineEvent::AssistantTextDelta {
                            session_id: sid,
                            turn_id: summary.turn_id,
                            delta: clean_final,
                        },
                    ))
                    .await;
            }
            if needs_reconcile || !saw_terminal {
                state
                    .ui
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

            let elapsed = started.elapsed();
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
            let tokens_per_second =
                (out_tokens > 0).then(|| (out_tokens as f64) / elapsed.as_secs_f64().max(0.001));
            state.usage.add_turn(&summary, elapsed, tokens_per_second);
            state
                .ui
                .send(InteractiveRuntimeUpdate::Telemetry {
                    tok_per_sec: tokens_per_second,
                    context_used_tokens: (summary.context_tokens > 0)
                        .then_some(summary.context_tokens),
                })
                .await;
        }
        Err(err) => {
            state.usage.add_failed_turn(started.elapsed());
            if matches!(err, RuntimeError::Cancelled) {
                state.own_turns.stop();
            }
            // `oms-runtime` unconditionally emits `EngineEvent::TurnFailed` on error.
            // Wait briefly for the forwarder to deliver it; only synthesize a fallback
            // `TurnFailed` if broadcast lag prevented delivery so `Working…` always clears.
            wait_for_forwarder_terminal(&metrics, None).await;
            let saw_terminal = metrics.last_terminal_run_id.load(Ordering::Acquire) != 0;
            if !saw_terminal {
                let msg = scrub_with_redactor(&redactor, &err.to_string());
                let code = if matches!(err, RuntimeError::Cancelled) {
                    "CANCELLED"
                } else {
                    "TURN_ERROR"
                };
                state
                    .ui
                    .send(InteractiveRuntimeUpdate::Engine(EngineEvent::TurnFailed {
                        session_id: sid,
                        run_id: RunId::initial(),
                        turn_id: TurnId::initial(),
                        code: code.to_owned(),
                        message: msg,
                    }))
                    .await;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::timeout;

    use super::*;

    #[tokio::test]
    async fn only_a_request_for_the_active_run_cancels_it() {
        let (cancel_tx, mut cancel_rx) = watch::channel(None);
        let active_run = Mutex::new(Some(ActiveRunHandle {
            run_id: RunId::new(2),
            turn_id: TurnId::new(5),
        }));

        cancel_tx.send(Some(RunId::new(1))).unwrap();
        let stale = timeout(
            Duration::from_millis(20),
            wait_for_turn_cancel(&mut cancel_rx, &active_run),
        );
        assert!(stale.await.is_err(), "run 1 has already ended");

        cancel_tx.send(Some(RunId::new(2))).unwrap();
        timeout(
            Duration::from_secs(5),
            wait_for_turn_cancel(&mut cancel_rx, &active_run),
        )
        .await
        .unwrap();
    }
}
