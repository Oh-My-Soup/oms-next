//! One turn of an agent that is a member of the swarm.

use std::pin::pin;

use oms_mesh::channels::{MemberEvent, MemberHandle, TurnOutcome};
use oms_runtime::{RuntimeError, SessionCoordinator, TurnSummary, UserMessageState};
use oms_sdk::CancelSignal;
use oms_security_runtime::StreamingLiteralRedactor;
use tokio::time::sleep;

use super::inbox::Inbox;
use crate::{runtime_stack::scrub_with_redactor, termination::CANCELLED_TURN_LIMIT};

/// Run a turn with `prompt` and with everything that others have written to the member. Without a
/// prompt, only the messages are there.
///
/// The turn is cancelled if `cancel` says so, and if somebody ends the member. An instruction for
/// the member also cancels it, and then it starts again with the instruction.
pub(super) async fn run_turn(
    member: &MemberHandle,
    inbox: &Inbox,
    coordinator: &mut SessionCoordinator,
    mut prompt: String,
    mut cancel: CancelSignal,
) -> Result<TurnSummary, RuntimeError> {
    loop {
        let mail = inbox.next_batch();
        if !mail.is_empty() {
            if !prompt.is_empty() {
                prompt.push_str("\n\n");
            }
            prompt.push_str(&mail.text());
        }

        let mut is_steered = false;
        let mut is_over = false;
        let result = {
            let (stop, stopped) = CancelSignal::channel();
            let mut turn = pin!(coordinator.run_turn_cancellable(&prompt, stopped));
            loop {
                tokio::select! {
                    biased;
                    result = &mut turn => break result,
                    () = cancel.cancelled(), if !is_over => {
                        is_over = true;
                        stop.send_replace(true);
                    }
                    event = member.next_event(), if !is_over => {
                        if let Some(event) = event {
                            is_steered |= matches!(event, MemberEvent::Steer(_));
                            inbox.take_in(event);
                        } else {
                            is_over = true;
                        }
                        if is_steered || is_over {
                            stop.send_replace(true);
                        }
                    }
                }
            }
        };

        // What the session does not have, the model has not seen.
        let is_unread = result.is_err()
            && coordinator.last_user_message_state() == UserMessageState::NotCommitted;
        if is_over || !is_steered {
            if is_unread {
                inbox.put_back(mail);
            }
            return result;
        }
        if !is_unread {
            prompt.clear();
        }
    }
}

/// Resolves when a member that somebody has ended had enough time to stop its turn. Dropping the
/// turn then ends its tools.
pub(super) async fn is_overdue(member: &MemberHandle) {
    member.killed().await;
    sleep(CANCELLED_TURN_LIMIT).await;
}

/// How a turn ended, for whoever asked for it, without the secrets of the session.
pub(super) fn outcome(
    result: &Result<TurnSummary, RuntimeError>,
    redactor: &StreamingLiteralRedactor,
) -> TurnOutcome {
    match result {
        Ok(summary) => TurnOutcome::Finished(scrub_with_redactor(redactor, &summary.final_text)),
        Err(error) => TurnOutcome::Failed(scrub_with_redactor(redactor, &error.to_string())),
    }
}
