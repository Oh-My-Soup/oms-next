//! Runs one user prompt as a turn.

use std::{
    future::pending,
    sync::{Arc, Mutex, PoisonError, atomic::Ordering},
    time::Instant,
};

use oms_contracts::{EngineEvent, RunId, SessionId, TurnId};
use oms_frontend_tui::{InteractiveRuntimeUpdate, NoticeLevel};
use oms_runtime::{ActiveRunHandle, RuntimeError};
use oms_sdk::CancelSignal;
use tokio::sync::watch;

use super::{
    TuiWorkerState,
    live_stack::wait_for_forwarder_terminal,
    notices::{collapse_single_line, send_notice},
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

/// Returns `true` if shutdown was signaled while processing the prompt.
#[expect(
    clippy::let_underscore_must_use,
    reason = "a closed UI or cancel receiver means the session is shutting down"
)]
pub(super) async fn handle_user_prompt(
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

    // Wire cooperative `CancelSignal` so `Esc` and shutdown cancel cleanly without dropping
    // `coordinator.run_turn_cancellable` mid-flight across SQLite commits.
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
                let code = if matches!(err, RuntimeError::Cancelled) {
                    "CANCELLED"
                } else {
                    "TURN_ERROR"
                };
                let _ = state
                    .update_tx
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

    *shutdown_rx.borrow()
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
