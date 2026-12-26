//! Steering notes that wait for the next turn of a session.

use std::{
    collections::BTreeMap,
    sync::{Arc, PoisonError},
};

use oms_frontend_acp::AcpError;
use oms_kernel::{KernelError, QueueItemState, QueueKind, SteeringQueue};
use oms_runtime::{UserMessageState, digest256_from_bytes};

use super::AcpSessionMeta;

/// Verus-verified `oms_kernel::SteeringQueue` paired with an external payload map keyed by
/// `QueueItemId`. Guarantees zero-loss ownership preservation and strict FIFO
/// restoration (`fifo_frozen`) whenever a turn fails or is cancelled before the session has the
/// note.
pub(super) struct AcpSteeringState {
    queue: SteeringQueue,
    payloads: BTreeMap<u64, String>,
}

impl AcpSteeringState {
    pub(super) fn new() -> Self {
        Self {
            queue: SteeringQueue::new(),
            payloads: BTreeMap::new(),
        }
    }

    pub(super) fn enqueue(&mut self, text: String) -> Result<u64, AcpError> {
        let digest = digest256_from_bytes(text.as_bytes());
        let idx = self
            .queue
            .enqueue(QueueKind::Steering, digest)
            .map_err(|error| AcpError::Io(format!("steering queue enqueue failed: {error:?}")))?;
        #[expect(
            clippy::indexing_slicing,
            reason = "SteeringQueue::enqueue returns the index of the item it just pushed"
        )]
        let item_id = self.queue.items()[idx].id.0;
        self.payloads.insert(item_id, text);
        Ok(item_id)
    }

    /// Claim the next pending steering item in strict FIFO order (`Restored -> Claimed` when
    /// `fifo_frozen`, else `Queued -> Claimed`) and transition it to `Submitted`.
    pub(super) fn claim_and_submit_next(&mut self) -> Result<Option<(u64, String)>, AcpError> {
        if self.queue.active_idx().is_some() {
            return Err(AcpError::Io(
                "steering queue invariant violation: active item already in flight".to_owned(),
            ));
        }

        let next_idx = if self.queue.is_fifo_frozen() {
            match self.queue.reclaim_next_restored() {
                Ok(idx) => Some(idx),
                Err(KernelError::InvalidStateTransition) => None,
                Err(error) => {
                    return Err(AcpError::Io(format!(
                        "steering queue reclaim_next_restored failed: {error:?}"
                    )));
                }
            }
        } else {
            match self.queue.claim_next_queued() {
                Ok(idx) => Some(idx),
                Err(KernelError::InvalidStateTransition) => None,
                Err(error) => {
                    return Err(AcpError::Io(format!(
                        "steering queue claim_next_queued failed: {error:?}"
                    )));
                }
            }
        };

        let Some(idx) = next_idx else {
            return Ok(None);
        };

        self.queue.submit_active(None).map_err(|error| {
            AcpError::Io(format!("steering queue submit_active failed: {error:?}"))
        })?;
        #[expect(
            clippy::indexing_slicing,
            reason = "idx was just returned by the queue's claim, which only yields in-range indices"
        )]
        let item_id = self.queue.items()[idx].id.0;
        let text = self.payloads.get(&item_id).cloned().unwrap_or_default();
        Ok(Some((item_id, text)))
    }

    /// Move the notes that no turn holds to the end of `other`, in their order.
    pub(super) fn move_waiting_to(&mut self, other: &mut Self) -> Result<(), AcpError> {
        for item in self.queue.items() {
            if matches!(
                item.state,
                QueueItemState::Queued | QueueItemState::Restored
            ) {
                if let Some(text) = self.payloads.remove(&item.id.0) {
                    other.enqueue(text)?;
                }
            }
        }
        Ok(())
    }

    /// `Submitted -> Accepted -> Recorded`: the session has the note.
    fn mark_accepted_and_recorded(&mut self, item_id: u64) {
        if self.queue.accept_active().is_ok() && self.queue.record_active().is_ok() {
            self.payloads.remove(&item_id);
        }
    }

    /// `Submitted -> Uncertain -> Recorded`: nobody knows whether the session has the note, and
    /// sending it again could duplicate it.
    fn mark_uncertain_and_recorded(&mut self, item_id: u64) {
        if self.queue.mark_active_uncertain().is_ok() && self.queue.record_active().is_ok() {
            self.payloads.remove(&item_id);
        }
    }

    /// `Submitted -> Rejected -> Restored`: the session does not have the note. Preserves the
    /// payload in `payloads` and activates `fifo_frozen` so later items cannot leapfrog.
    fn reject_and_restore(&mut self) {
        if self.queue.reject_active().is_ok() {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "follows a successful reject; a refusal leaves the item active, which the next claim reports"
            )]
            let _ = self.queue.restore_active();
        }
    }
}

/// Settles a claimed steering note exactly once, also if `prompt` is dropped.
///
/// The note is part of the user message of the turn. So it returns to the queue only if that
/// message was not committed. Otherwise the next prompt would send it a second time.
pub(super) struct ActiveSteeringGuard {
    meta: Arc<AcpSessionMeta>,
    item_id: Option<u64>,
    /// What is known if the turn is dropped.
    message_state: UserMessageState,
}

impl ActiveSteeringGuard {
    pub(super) fn new(meta: Arc<AcpSessionMeta>, item_id: Option<u64>) -> Self {
        Self {
            meta,
            item_id,
            message_state: UserMessageState::NotCommitted,
        }
    }

    /// The turn starts now, so its user message can be committed at any time.
    pub(super) fn turn_starts(&mut self) {
        self.message_state = UserMessageState::Unknown;
    }

    /// The turn has ended, and `message_state` tells what became of its user message.
    pub(super) fn turn_ended(mut self, message_state: UserMessageState) {
        self.message_state = message_state;
    }
}

impl Drop for ActiveSteeringGuard {
    fn drop(&mut self) {
        let Some(item_id) = self.item_id else {
            return;
        };
        let mut steering = self
            .meta
            .steering
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match self.message_state {
            UserMessageState::NotCommitted => steering.reject_and_restore(),
            UserMessageState::Committed => steering.mark_accepted_and_recorded(item_id),
            UserMessageState::Unknown => steering.mark_uncertain_and_recorded(item_id),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, atomic::AtomicU64};

    use super::*;

    fn session_with_notes(notes: &[&str]) -> Arc<AcpSessionMeta> {
        let mut steering = AcpSteeringState::new();
        for note in notes {
            steering.enqueue((*note).to_owned()).unwrap();
        }
        Arc::new(AcpSessionMeta {
            session_id: "sess-1".to_owned(),
            numeric_id: 1,
            branch_id: AtomicU64::new(1),
            lease_epoch: AtomicU64::new(1),
            active_run_tracker: Arc::new(Mutex::new(None)),
            cancel_slot: Mutex::new(None),
            steering: Mutex::new(steering),
            last_run_id: AtomicU64::new(0),
            last_turn_id: AtomicU64::new(0),
            is_stale: std::sync::atomic::AtomicBool::new(false),
            workspace: std::path::PathBuf::from("."),
            current_mode: Mutex::new("default".to_owned()),
            current_model: Mutex::new("test-model".to_owned()),
            current_effort: Mutex::new(oms_contracts::EffortPolicy::Auto),
            prompt_usage: Mutex::new(BTreeMap::new()),
        })
    }

    fn claim(meta: &Arc<AcpSessionMeta>) -> Option<(ActiveSteeringGuard, String)> {
        let claimed = meta
            .steering
            .lock()
            .unwrap()
            .claim_and_submit_next()
            .unwrap();
        claimed.map(|(id, text)| (ActiveSteeringGuard::new(Arc::clone(meta), Some(id)), text))
    }

    #[test]
    fn a_note_returns_only_if_the_session_does_not_have_it() {
        for (state, next) in [
            (UserMessageState::NotCommitted, "first"),
            (UserMessageState::Committed, "second"),
            (UserMessageState::Unknown, "second"),
        ] {
            let meta = session_with_notes(&["first", "second"]);
            let (mut guard, text) = claim(&meta).unwrap();
            assert_eq!(text, "first");
            guard.turn_starts();
            guard.turn_ended(state);
            assert_eq!(claim(&meta).unwrap().1, next, "{state:?}");
        }
    }

    #[test]
    fn a_note_that_a_turn_holds_does_not_move() {
        let old = session_with_notes(&["first", "second", "third"]);
        let new = session_with_notes(&["zeroth"]);
        let (_guard, text) = claim(&old).unwrap();
        assert_eq!(text, "first");
        old.steering
            .lock()
            .unwrap()
            .move_waiting_to(&mut new.steering.lock().unwrap())
            .unwrap();
        for expected in ["zeroth", "second", "third"] {
            let (mut guard, text) = claim(&new).unwrap();
            assert_eq!(text, expected);
            guard.turn_starts();
            guard.turn_ended(UserMessageState::Committed);
        }
        assert!(claim(&new).is_none());
    }

    #[test]
    fn a_dropped_prompt_returns_the_note_only_before_the_turn_starts() {
        let meta = session_with_notes(&["first"]);
        drop(claim(&meta).unwrap());
        let (mut guard, text) = claim(&meta).unwrap();
        assert_eq!(text, "first");
        guard.turn_starts();
        drop(guard);
        assert!(claim(&meta).is_none());
    }
}
