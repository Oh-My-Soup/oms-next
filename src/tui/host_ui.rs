//! Physically separated non-security `HostUiRequest` / `HostUiResponse` router for the TUI
//! (RFC-0001 §4.4 Slot 6, `R16`).
//!
//! # Security Invariant (`R16`)
//! - Uses exclusively [`oms_frontend_tui::UntrustedFrontendUiHandle::new_channel`] so ordinary
//!   `HostUiResponse` replies NEVER share channels, types, or credentials with
//!   [`oms_frontend_tui::TrustedTuiApprovalChannel`] or
//!   [`oms_frontend_tui::TrustedApprovalDriver`].
//! - Pending waiters are strictly bounded by [`MAX_PENDING_HOST_UI_REQUESTS`] (`CS-37`) and clean
//!   up deterministically on timeout, cancellation, or shutdown.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use oms_contracts::{EngineEvent, HostUiRequest, HostUiResponse};
use oms_frontend_tui::{InteractiveRuntimeUpdate, request_id_of};
use tokio::sync::{mpsc, oneshot, watch};

use super::wait_for_shutdown;
use crate::config::OmsResult;

/// Maximum concurrent in-flight non-security `HostUiRequest` dialogs (`CS-37`).
const MAX_PENDING_HOST_UI_REQUESTS: usize = 64;

/// Bounded R16-isolated broker matching `HostUiRequest` prompts with `HostUiResponse` replies
/// arriving from [`oms_frontend_tui::UntrustedFrontendUiHandle`].
#[derive(Debug, Clone, Default)]
pub struct HostUiBroker {
    pending: Arc<Mutex<BTreeMap<String, oneshot::Sender<HostUiResponse>>>>,
}

impl HostUiBroker {
    /// Create a fresh empty [`HostUiBroker`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Dispatch a non-security [`HostUiRequest`] to the TUI over `updates` and await its matching
    /// [`HostUiResponse`] up to `timeout`, cleaning up pending state on timeout or cancellation.
    pub async fn request_via(
        &self,
        updates: &mpsc::Sender<InteractiveRuntimeUpdate>,
        request: HostUiRequest,
        timeout: Duration,
    ) -> OmsResult<HostUiResponse> {
        let req_id = request_id_of(&request).trim().to_owned();
        if req_id.is_empty() {
            return Err("HostUiRequest must have a non-empty request_id".to_owned());
        }

        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            if guard.contains_key(&req_id) {
                return Err(format!(
                    "duplicate pending HostUiRequest request_id `{req_id}`"
                ));
            }
            if guard.len() >= MAX_PENDING_HOST_UI_REQUESTS {
                return Err(format!(
                    "too many pending HostUiRequest dialogs (limit {MAX_PENDING_HOST_UI_REQUESTS})"
                ));
            }
            guard.insert(req_id.clone(), tx);
        }

        let mut cleanup_guard = PendingRequestGuard {
            broker: self,
            req_id: req_id.clone(),
            active: true,
        };

        if updates
            .send(InteractiveRuntimeUpdate::Engine(
                EngineEvent::HostUiRequested(request),
            ))
            .await
            .is_err()
        {
            return Err("TUI closed before HostUiRequest could be displayed".to_owned());
        }

        if let Ok(Ok(response)) = tokio::time::timeout(timeout, rx).await {
            cleanup_guard.active = false;
            Ok(response)
        } else {
            Ok(HostUiResponse::Dismissed { request_id: req_id })
        }
    }

    /// Deliver an incoming non-security [`HostUiResponse`] to its awaiting caller, returning
    /// `true` if a matching pending request was resolved.
    pub fn deliver(&self, response: HostUiResponse) -> bool {
        let req_id = response_id_of(&response).to_owned();
        let waiter = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&req_id);
        match waiter {
            Some(tx) => tx.send(response).is_ok(),
            None => false,
        }
    }

    /// Dismiss all pending requests when the TUI shuts down so no caller hangs.
    pub fn dismiss_all(&self) {
        let drained: BTreeMap<String, oneshot::Sender<HostUiResponse>> = {
            let mut guard = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        for (request_id, tx) in drained {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "caller may have already timed out or dropped its receiver"
            )]
            let _ = tx.send(HostUiResponse::Dismissed { request_id });
        }
    }

    fn remove_pending(&self, req_id: &str) {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(req_id);
    }
}

struct PendingRequestGuard<'a> {
    broker: &'a HostUiBroker,
    req_id: String,
    active: bool,
}

impl Drop for PendingRequestGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            self.broker.remove_pending(&self.req_id);
        }
    }
}

/// Runtime bridge pairing a shared [`HostUiBroker`] with the TUI update channel so worker
/// commands and non-security dialogs can dispatch [`HostUiRequest`] prompts isolated from `R16`
/// approvals.
#[derive(Debug, Clone)]
pub(super) struct HostUiPort {
    broker: Arc<HostUiBroker>,
    updates: mpsc::Sender<InteractiveRuntimeUpdate>,
}

impl HostUiPort {
    /// Bind `broker` to `updates` for dispatching non-security [`HostUiRequest`] dialogs.
    pub(super) fn new(
        broker: Arc<HostUiBroker>,
        updates: mpsc::Sender<InteractiveRuntimeUpdate>,
    ) -> Self {
        Self { broker, updates }
    }

    /// Borrow the underlying [`HostUiBroker`].
    #[cfg(all(test, feature = "provider-ollama"))]
    pub(super) const fn broker(&self) -> &Arc<HostUiBroker> {
        &self.broker
    }

    /// Dispatch a non-security [`HostUiRequest`] to the TUI and await its [`HostUiResponse`].
    pub(super) async fn request(
        &self,
        request: HostUiRequest,
        timeout: Duration,
    ) -> OmsResult<HostUiResponse> {
        self.broker
            .request_via(&self.updates, request, timeout)
            .await
    }

    /// Dismiss all pending non-security dialogs on worker shutdown.
    pub(super) fn dismiss_all(&self) {
        self.broker.dismiss_all();
    }
}

/// Extract the `request_id` string from any [`HostUiResponse`] variant.
pub(super) fn response_id_of(response: &HostUiResponse) -> &str {
    match response {
        HostUiResponse::OptionSelected { request_id, .. }
        | HostUiResponse::InputProvided { request_id, .. }
        | HostUiResponse::Acknowledged { request_id }
        | HostUiResponse::Dismissed { request_id } => request_id,
    }
}

/// Dedicated background router delivering non-security [`HostUiResponse`] messages from
/// [`oms_frontend_tui::UntrustedFrontendUiHandle`] to [`HostUiBroker`] even while a turn is active.
pub(super) async fn run_host_ui_router(
    mut host_ui_rx: mpsc::Receiver<HostUiResponse>,
    broker: Arc<HostUiBroker>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        let next = tokio::select! {
            biased;
            () = wait_for_shutdown(&mut shutdown_rx) => None,
            response = host_ui_rx.recv() => response,
        };
        let Some(response) = next else {
            break;
        };
        let _ = broker.deliver(response);
    }
    broker.dismiss_all();
}

#[cfg(test)]
mod tests {
    use oms_contracts::{
        ApprovalDecision, ApprovalRequest, ApprovalSeverity, ArtifactDigest, AuthorizationBinding,
        BranchId, CapabilityEpoch, CapabilitySpec, ContentDigest, FsConstraints, LeaseEpoch,
        LogicalCallId, PolicyEpoch, ResourceHandleId, SessionId, SpeculationClass,
    };
    use oms_frontend_tui::{
        ApprovalChannelError, InteractiveTuiSession, TrustedTuiApprovalChannel, UiChromeConfig,
        UntrustedFrontendUiHandle, UntrustedUiEvent,
    };
    use oms_sdk::TrustedApprovalChannel as _;

    use super::*;

    #[tokio::test]
    async fn host_ui_request_round_trips_through_untrusted_handle_isolated_from_approvals() {
        let (_approval_channel, approval_driver, _unused) =
            TrustedTuiApprovalChannel::new_isolated(16, Duration::from_secs(5));
        let (untrusted_handle, host_ui_rx) = UntrustedFrontendUiHandle::new_channel(16);
        let (update_tx, update_rx) = mpsc::channel(32);
        let (prompt_tx, _prompt_rx) = mpsc::channel(4);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let broker = Arc::new(HostUiBroker::new());
        let router_task = tokio::spawn(run_host_ui_router(
            host_ui_rx,
            Arc::clone(&broker),
            shutdown_rx,
        ));

        let mut session = InteractiveTuiSession::new(
            UiChromeConfig::default(),
            approval_driver,
            update_rx,
            prompt_tx,
        )
        .with_untrusted_ui_handle(untrusted_handle.clone());

        // R16: Untrusted handle MUST reject approval injection attempts.
        let forged = untrusted_handle
            .submit_ui_event(UntrustedUiEvent::AttemptedApprovalInjection {
                approval_id: "appr-1".to_owned(),
                forged_approve: true,
            })
            .await;
        assert_eq!(forged, Err(ApprovalChannelError::UntrustedChannelRejected));

        // Dispatch a non-security SelectOption HostUiRequest via HostUiBroker.
        let req = HostUiRequest::SelectOption {
            request_id: "ui-select-1".to_owned(),
            prompt: "Select format".to_owned(),
            options: vec!["json".to_owned(), "markdown".to_owned()],
        };
        let broker_clone = Arc::clone(&broker);
        let update_tx_clone = update_tx.clone();
        let pending_reply = tokio::spawn(async move {
            broker_clone
                .request_via(&update_tx_clone, req, Duration::from_secs(5))
                .await
        });

        // Drain the update into the TUI session and confirm option 0 via the R16-isolated dialog.
        tokio::task::yield_now().await;
        session.drain_pending_updates(1_000);
        let pending_req = session
            .state
            .dock
            .pending_host_ui
            .clone()
            .expect("pending HostUiRequest must be displayed in dock");
        let reply = session
            .state
            .host_ui_dialog
            .build_accept_response(&pending_req);
        session.state.resolve_pending_host_ui();
        assert!(untrusted_handle.try_submit_host_ui_response(reply).unwrap());

        let response = pending_reply.await.unwrap().unwrap();
        assert_eq!(
            response,
            HostUiResponse::OptionSelected {
                request_id: "ui-select-1".to_owned(),
                index: 0,
            }
        );

        // R16: Verify an approval request STILL fails closed on timeout without trusted key input,
        // unaffected by HostUi responses on the untrusted handle.
        let (fast_approval, _driver2, _untrusted2) =
            TrustedTuiApprovalChannel::new_isolated(8, Duration::from_millis(40));
        let ws = ResourceHandleId::new("workspace").unwrap();
        let approval_req = ApprovalRequest {
            approval_id: "appr-isolated".to_owned(),
            summary: "shell: echo hi".to_owned(),
            requested_capabilities: vec![CapabilitySpec::FsRead {
                root_handle: ws.clone(),
                subpath: None,
                constraints: FsConstraints::default(),
            }],
            severity: ApprovalSeverity::Medium,
            speculation_class: SpeculationClass::None,
            binding: AuthorizationBinding {
                module_digest: ArtifactDigest::sha256_of(b"test-module"),
                tool_id: "shell".to_owned(),
                finalized_op_digest: ContentDigest::sha256_of(b"{}"),
                resolved_resource_ids: vec![ws],
                logical_call_id: LogicalCallId::initial(),
                session_id: SessionId::initial(),
                branch_id: BranchId::initial(),
                lease_epoch: LeaseEpoch::initial(),
                policy_epoch: PolicyEpoch::initial(),
                capability_epoch: CapabilityEpoch::initial(),
            },
        };
        let decision = fast_approval.request_approval(approval_req).await.unwrap();
        assert!(matches!(decision, ApprovalDecision::Denied { .. }));

        shutdown_tx.send_replace(true);
        router_task.await.unwrap();
    }

    #[tokio::test]
    async fn duplicate_request_id_is_rejected_without_overwriting_pending_waiter() {
        let broker = Arc::new(HostUiBroker::new());
        let (update_tx, mut update_rx) = mpsc::channel(8);
        let port = HostUiPort::new(Arc::clone(&broker), update_tx);

        let first_req = HostUiRequest::PromptInput {
            request_id: "dup-1".to_owned(),
            prompt: "First".to_owned(),
            placeholder: None,
        };
        let port_clone = port.clone();
        let first_waiter =
            tokio::spawn(
                async move { port_clone.request(first_req, Duration::from_secs(5)).await },
            );
        assert!(update_rx.recv().await.is_some());

        // Second request with the same request_id MUST be rejected fail-closed.
        let dup_req = HostUiRequest::PromptInput {
            request_id: "dup-1".to_owned(),
            prompt: "Duplicate".to_owned(),
            placeholder: None,
        };
        let err = port
            .request(dup_req, Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(err.contains("duplicate"), "{err}");

        // Original waiter MUST remain intact and receive its response.
        assert!(broker.deliver(HostUiResponse::InputProvided {
            request_id: "dup-1".to_owned(),
            value: "kept-first".to_owned(),
        }));
        assert_eq!(
            first_waiter.await.unwrap().unwrap(),
            HostUiResponse::InputProvided {
                request_id: "dup-1".to_owned(),
                value: "kept-first".to_owned(),
            }
        );
    }
}
