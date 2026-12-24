//! The stored messages of the open session, shown in the transcript.

use oms_contracts::{CanonicalMessage, EngineEvent, SessionHeader};
use oms_frontend_tui::{InteractiveRuntimeUpdate, history_tail};
use oms_sdk::SessionStore as _;

use super::TuiWorkerState;
use crate::{
    config::OmsResult,
    session_resume::{existing_session, open_session_store},
};

/// Replace the transcript by the stored messages of the open session. Without any, the welcome
/// card appears.
pub(super) async fn show_history(state: &mut TuiWorkerState) {
    let context_used_tokens = if let Some(live) = &state.active {
        let coordinator = &live.stack.coordinator;
        state.ui.send(history(coordinator.transcript())).await;
        let tokens = coordinator.estimated_history_tokens();
        state.usage.set_context_tokens(tokens);
        tokens
    } else {
        match stored_history(state).await {
            Ok(Some((header, messages))) => {
                state.ui.send(history(&messages)).await;
                state
                    .ui
                    .send(InteractiveRuntimeUpdate::Engine(
                        EngineEvent::SessionReady {
                            session_id: header.session_id,
                            branch_id: header.active_branch_id,
                            lease_epoch: header.lease_epoch,
                        },
                    ))
                    .await;
            }
            Ok(None) => {
                state.ui.send(history(&[])).await;
            }
            Err(problem) => {
                state.ui.error("HISTORY", problem).await;
            }
        }
        0
    };
    state
        .ui
        .send(InteractiveRuntimeUpdate::Telemetry {
            tok_per_sec: None,
            context_used_tokens: Some(context_used_tokens),
        })
        .await;
}

fn history(messages: &[CanonicalMessage]) -> InteractiveRuntimeUpdate {
    let shown = history_tail(messages);
    InteractiveRuntimeUpdate::HydrateTranscript {
        messages: shown.to_vec(),
        omitted: messages.len() - shown.len(),
    }
}

/// The open session while no runtime holds it. The header names the branch that is open.
async fn stored_history(
    state: &TuiWorkerState,
) -> OmsResult<Option<(SessionHeader, Vec<CanonicalMessage>)>> {
    let Some((session_id, branch_id)) = state.open_session() else {
        return Ok(None);
    };
    let Some(store) = open_session_store(&state.opts.data_dir)? else {
        return Ok(None);
    };
    let mut header = existing_session(&store, session_id)?;
    header.active_branch_id = branch_id;
    let messages = store
        .load_transcript(session_id, branch_id)
        .await
        .map_err(|error| format!("failed reading session {}: {error}", session_id.as_u64()))?;
    Ok(Some((header, messages)))
}
