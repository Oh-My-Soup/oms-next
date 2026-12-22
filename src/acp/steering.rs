//! Steering notes that wait for the next turn of a session.

use std::{
    collections::BTreeMap,
    sync::{Arc, PoisonError},
};

use oms_frontend_acp::AcpError;
use oms_kernel::{KernelError, QueueKind, SteeringQueue};
use oms_runtime::digest256_from_bytes;

use super::AcpSessionMeta;

/// Verus-verified `oms_kernel::SteeringQueue` paired with an external payload map keyed by
/// `QueueItemId` (`H20`). Guarantees zero-loss ownership preservation and strict FIFO
/// restoration (`fifo_frozen`) whenever a turn fails or is cancelled before acceptance.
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

    /// `Submitted -> Accepted -> Recorded` upon successful turn acceptance.
    fn mark_accepted_and_recorded(&mut self, item_id: u64) {
        if self.queue.accept_active().is_ok() && self.queue.record_active().is_ok() {
            self.payloads.remove(&item_id);
        }
    }

    /// `Submitted -> Rejected -> Restored` upon turn failure or cancellation, preserving the
    /// payload in `payloads` and activating `fifo_frozen` so later items cannot leapfrog.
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

/// RAII guard guaranteeing any submitted steering item is restored in FIFO order if `prompt`
/// exits via error, cancellation, or drop without explicitly accepting it (`H20`).
pub(super) struct ActiveSteeringGuard {
    meta: Arc<AcpSessionMeta>,
    item_id: Option<u64>,
    resolved: bool,
}

impl ActiveSteeringGuard {
    pub(super) fn new(meta: Arc<AcpSessionMeta>, item_id: Option<u64>) -> Self {
        Self {
            meta,
            item_id,
            resolved: false,
        }
    }

    pub(super) fn accept(mut self) {
        if let Some(id) = self.item_id {
            let mut st = self
                .meta
                .steering
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            st.mark_accepted_and_recorded(id);
        }
        self.resolved = true;
    }

    pub(super) fn restore(mut self) {
        if self.item_id.is_some() {
            let mut st = self
                .meta
                .steering
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            st.reject_and_restore();
        }
        self.resolved = true;
    }
}

impl Drop for ActiveSteeringGuard {
    fn drop(&mut self) {
        if !self.resolved && self.item_id.is_some() {
            let mut st = self
                .meta
                .steering
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            st.reject_and_restore();
        }
    }
}
