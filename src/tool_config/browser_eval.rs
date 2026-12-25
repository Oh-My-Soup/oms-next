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
