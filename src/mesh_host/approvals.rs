//! Where a subagent asks before it uses a tool: at the same place as the main agent, with its name
//! in front.

use std::sync::Arc;

use async_trait::async_trait;
use oms_contracts::{ApprovalDecision, ApprovalRequest};
use oms_sdk::{SdkError, TrustedApprovalChannel};

/// The approval channel of the main agent for one of its subagents.
///
/// It decides nothing. Whoever answers sees who asks, and the answer is bound to the call.
pub(super) struct NamedApprovals {
    channel: Arc<dyn TrustedApprovalChannel>,
    /// Who asks, for people.
    who: String,
}

impl NamedApprovals {
    pub(super) fn new(channel: Arc<dyn TrustedApprovalChannel>, who: String) -> Self {
        Self { channel, who }
    }
}

#[async_trait]
impl TrustedApprovalChannel for NamedApprovals {
    async fn request_approval(
        &self,
        mut req: ApprovalRequest,
    ) -> Result<ApprovalDecision, SdkError> {
        req.summary = format!("{}: {}", self.who, req.summary);
        self.channel.request_approval(req).await
    }
}
