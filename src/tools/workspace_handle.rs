//! Binds built-in static tool capabilities that declare the published `workspace-root`
//! placeholder handle to the host's registered workspace handle (`workspace`), matching what
//! `oms-runtime` (`limit_tools`) does for store modules while leaving conflict footprints untouched
//! so built-in tools and store modules conflict on the same `workspace-root` resource name.

use std::sync::Arc;

use async_trait::async_trait;
use oms_contracts::{
    CapabilitySpec, ConflictFootprint, ResourceHandleId, ToolDescriptor, ToolInvocation, ToolOutput,
};
use oms_sdk::{SdkError, Tool, ToolExecutionContext};
use oms_store::with_workspace_handle;
use serde_json::Value;

/// Built-in static tool whose declared and per-invocation capabilities use the host workspace
/// handle instead of the published `workspace-root` placeholder.
struct WorkspaceHandleTool {
    inner: Arc<dyn Tool>,
    host_handle: ResourceHandleId,
}

/// Bind `tool`'s `workspace-root` capability handles to `host_handle`.
pub(super) fn bind_workspace_handle(
    tool: Arc<dyn Tool>,
    host_handle: ResourceHandleId,
) -> Arc<dyn Tool> {
    Arc::new(WorkspaceHandleTool {
        inner: tool,
        host_handle,
    })
}

#[async_trait]
impl Tool for WorkspaceHandleTool {
    fn descriptor(&self) -> ToolDescriptor {
        let mut descriptor = self.inner.descriptor();
        descriptor.required_capabilities =
            with_workspace_handle(&descriptor.required_capabilities, &self.host_handle);
        descriptor
    }

    fn invocation_capabilities(&self, arguments: &Value) -> Result<Vec<CapabilitySpec>, SdkError> {
        let capabilities = self.inner.invocation_capabilities(arguments)?;
        Ok(with_workspace_handle(&capabilities, &self.host_handle))
    }

    fn invocation_footprint(&self, arguments: &Value) -> Option<ConflictFootprint> {
        self.inner.invocation_footprint(arguments)
    }

    async fn execute(
        &self,
        invocation: ToolInvocation,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, SdkError> {
        self.inner.execute(invocation, ctx).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use oms_contracts::{
        ApprovalSeverity, CapabilitySpec, ConflictFootprint, FsConstraints, MountMode,
        ResourceHandleId, SchedulingClass, SpeculationClass, ToolDescriptor, ToolInvocation,
        ToolOutput,
    };
    use oms_sdk::{SdkError, Tool, ToolExecutionContext};
    use serde_json::{Value, json};

    use super::bind_workspace_handle;

    struct StubWorkspaceTool;

    #[async_trait::async_trait]
    impl Tool for StubWorkspaceTool {
        fn descriptor(&self) -> ToolDescriptor {
            let placeholder = ResourceHandleId::new("workspace-root").unwrap();
            ToolDescriptor {
                tool_id: "stub_workspace_tool".to_owned(),
                description: "stub".to_owned(),
                input_schema_json: json!({}),
                scheduling_class: SchedulingClass::Read,
                conflict_footprint: Some(ConflictFootprint {
                    read_resources: vec![placeholder.clone()],
                    write_resources: Vec::new(),
                    exclusive_lock_keys: Vec::new(),
                }),
                approval_severity: ApprovalSeverity::Low,
                speculation_class: SpeculationClass::None,
                mount_mode: MountMode::TopLevel,
                required_capabilities: vec![CapabilitySpec::FsRead {
                    root_handle: placeholder,
                    subpath: None,
                    constraints: FsConstraints::default(),
                }],
            }
        }

        fn invocation_capabilities(
            &self,
            _arguments: &Value,
        ) -> Result<Vec<CapabilitySpec>, SdkError> {
            Ok(vec![CapabilitySpec::FsWrite {
                root_handle: ResourceHandleId::new("workspace-root").unwrap(),
                subpath: None,
                max_write_bytes: None,
            }])
        }

        fn invocation_footprint(&self, _arguments: &Value) -> Option<ConflictFootprint> {
            let placeholder = ResourceHandleId::new("workspace-root").unwrap();
            Some(ConflictFootprint {
                read_resources: Vec::new(),
                write_resources: vec![placeholder],
                exclusive_lock_keys: Vec::new(),
            })
        }

        async fn execute(
            &self,
            _invocation: ToolInvocation,
            _ctx: ToolExecutionContext,
        ) -> Result<ToolOutput, SdkError> {
            Err(SdkError::connection_lost("stub tool does not execute"))
        }
    }

    #[test]
    fn workspace_handle_wrapper_rewrites_capabilities_and_preserves_footprints() {
        let host = ResourceHandleId::new("workspace").unwrap();
        let placeholder = ResourceHandleId::new("workspace-root").unwrap();
        let wrapped = bind_workspace_handle(Arc::new(StubWorkspaceTool), host.clone());

        let descriptor = wrapped.descriptor();
        assert_eq!(
            descriptor.required_capabilities,
            vec![CapabilitySpec::FsRead {
                root_handle: host.clone(),
                subpath: None,
                constraints: FsConstraints::default(),
            }]
        );
        assert_eq!(
            descriptor.conflict_footprint,
            Some(ConflictFootprint {
                read_resources: vec![placeholder.clone()],
                write_resources: Vec::new(),
                exclusive_lock_keys: Vec::new(),
            })
        );

        let inv_caps = wrapped.invocation_capabilities(&json!({})).unwrap();
        assert_eq!(
            inv_caps,
            vec![CapabilitySpec::FsWrite {
                root_handle: host,
                subpath: None,
                max_write_bytes: None,
            }]
        );
        assert_eq!(
            wrapped.invocation_footprint(&json!({})),
            Some(ConflictFootprint {
                read_resources: Vec::new(),
                write_resources: vec![placeholder],
                exclusive_lock_keys: Vec::new(),
            })
        );
    }
}
