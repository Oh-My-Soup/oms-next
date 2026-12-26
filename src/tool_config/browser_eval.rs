//! SSRF-guarded wrapper around [`oms_tool_browser::BrowserEvaluateTool`] sharing the same
//! [`oms_tool_browser::BrowserSupervisor`] and per-origin allowlist checks as
//! [`super::GuardedBrowserTool`].

#![forbid(unsafe_code)]

use std::{collections::BTreeSet, sync::Arc};

use async_trait::async_trait;
use oms_contracts::{
    CapabilitySpec, ConflictFootprint, ToolDescriptor, ToolInvocation, ToolOutput,
};
use oms_sdk::{SdkError, Tool, ToolExecutionContext};
use oms_tool_browser::{BrowserEvaluateTool, BrowserSupervisor, NormalizedOrigin};
use serde_json::Value;
use tokio::sync::Mutex;

use super::check_browser_capabilities;

/// Wraps [`BrowserEvaluateTool`] with the exact same per-origin loopback/private-network
/// capability check used by [`super::GuardedBrowserTool`], ensuring JavaScript evaluation
/// remains strictly gated behind `BROWSER_EVAL_CAPABILITY_HANDLE` and configured `browser_origins`.
pub(crate) struct GuardedBrowserEvaluateTool {
    inner: BrowserEvaluateTool,
    allowed_origins: BTreeSet<NormalizedOrigin>,
}

impl GuardedBrowserEvaluateTool {
    pub(super) fn new(
        supervisor: Arc<Mutex<BrowserSupervisor>>,
        allowed_origins: BTreeSet<NormalizedOrigin>,
    ) -> Self {
        Self {
            inner: BrowserEvaluateTool::new(supervisor),
            allowed_origins,
        }
    }
}

#[async_trait]
impl Tool for GuardedBrowserEvaluateTool {
    fn descriptor(&self) -> ToolDescriptor {
        self.inner.descriptor()
    }

    fn invocation_capabilities(&self, arguments: &Value) -> Result<Vec<CapabilitySpec>, SdkError> {
        let capabilities = self.inner.invocation_capabilities(arguments)?;
        check_browser_capabilities(&self.allowed_origins, &capabilities)?;
        Ok(capabilities)
    }

    fn invocation_footprint(&self, arguments: &Value) -> Option<ConflictFootprint> {
        self.inner.invocation_footprint(arguments)
    }

    async fn execute(
        &self,
        invocation: ToolInvocation,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, SdkError> {
        check_browser_capabilities(&self.allowed_origins, &invocation.granted_capabilities)?;
        self.inner.execute(invocation, ctx).await
    }
}

#[cfg(test)]
mod tests {
    use oms_contracts::{ApprovalSeverity, NetworkProtocol, RedirectPolicy, SchedulingClass};
    use oms_tool_browser::{BROWSER_EVAL_CAPABILITY_HANDLE, BrowserToolConfig};
    use serde_json::json;

    use super::*;

    #[test]
    fn browser_evaluate_tool_declares_eval_handle_and_enforces_origin_allowlist() {
        let supervisor = Arc::new(Mutex::new(BrowserSupervisor::new(
            BrowserToolConfig::default(),
        )));
        let mut allowed = BTreeSet::new();
        allowed.insert(NormalizedOrigin::parse("https://example.com").unwrap());
        let tool = GuardedBrowserEvaluateTool::new(supervisor, allowed.clone());

        let descriptor = tool.descriptor();
        assert_eq!(descriptor.scheduling_class, SchedulingClass::Exec);
        assert_eq!(descriptor.approval_severity, ApprovalSeverity::High);
        assert!(descriptor.required_capabilities.iter().any(|cap| matches!(
            cap,
            CapabilitySpec::ProcessSpawn { allowed_program_handles, .. }
                if allowed_program_handles
                    .iter()
                    .any(|handle| handle.as_str() == BROWSER_EVAL_CAPABILITY_HANDLE)
        )));

        // Without an open managed browser tab, capability resolution fails closed.
        let missing_tab = tool
            .invocation_capabilities(&json!({"expression": "1 + 1"}))
            .unwrap_err();
        assert!(
            matches!(missing_tab, SdkError::NotFound(_)),
            "{missing_tab:?}"
        );

        check_browser_capabilities(
            &allowed,
            &[CapabilitySpec::NetworkConnect {
                origin: "https://example.com".to_owned(),
                protocol: NetworkProtocol::Https,
                redirect_policy: RedirectPolicy::DenyAll,
            }],
        )
        .unwrap();

        let blocked = check_browser_capabilities(
            &allowed,
            &[CapabilitySpec::NetworkConnect {
                origin: "http://127.0.0.1:8080".to_owned(),
                protocol: NetworkProtocol::Http,
                redirect_policy: RedirectPolicy::DenyAll,
            }],
        )
        .unwrap_err();
        assert!(
            matches!(blocked, SdkError::CapabilityDenied(_)),
            "{blocked:?}"
        );
    }
}
