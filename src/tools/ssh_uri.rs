//! Bridges `ssh://` and TRAMP (`/ssh:host:/path`) remote file URIs on `read_file`,
//! `write_file`, and `list_dir` through `oms-tool-ssh`'s [`oms_tool_ssh::SshFileTransfer`].
//!
//! # Security Invariants (`R13`, `R19`, `CS-34`)
//! - `#![forbid(unsafe_code)]`
//! - Local paths delegate unchanged to the inner brokered `oms-tool-files` tool.
//! - Remote `ssh://` / TRAMP paths fail closed unless `known_hosts` pins the target host,
//!   `allowed_hosts` (when configured) permits the host, and the runtime grants both
//!   `ProcessSpawn` (`ssh`) and `NetworkConnect` (`ssh://<host>:<port>`, `RedirectPolicy::DenyAll`).

#![forbid(unsafe_code)]

use std::{fs, io, sync::Arc};

use async_trait::async_trait;
use oms_contracts::{
    CapabilitySpec, ConflictFootprint, ContentBlock, NetworkProtocol, RedirectPolicy,
    ResourceHandleId, ToolDescriptor, ToolInvocation, ToolOutput,
};
use oms_sdk::{SdkError, Tool, ToolExecutionContext};
use oms_tool_ssh::{
    AuthMethod, KnownHostsStore, SshFileTransfer, SshTool, TrampPath, parse_ssh_destination,
};
use serde_json::{Value, json};

/// Which file-tool operation an [`SshUriFileTool`] wraps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SshUriOp {
    ReadFile,
    WriteFile,
    ListDir,
}

/// Decorator around an `oms-tool-files` tool that dispatches `ssh://` and TRAMP
/// (`/ssh:host:/path`) paths through [`SshFileTransfer`].
pub(super) struct SshUriFileTool {
    inner: Arc<dyn Tool>,
    ssh_tool: Arc<SshTool>,
    op: SshUriOp,
}

impl SshUriFileTool {
    pub(super) fn new(inner: Arc<dyn Tool>, ssh_tool: Arc<SshTool>, op: SshUriOp) -> Self {
        Self {
            inner,
            ssh_tool,
            op,
        }
    }

    fn remote_path_from_args(arguments: &Value) -> Option<&str> {
        let raw = arguments
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())?;
        TrampPath::is_remote_path(raw).then_some(raw)
    }

    fn build_transfer(&self) -> Result<SshFileTransfer, SdkError> {
        let cfg = self.ssh_tool.config();
        let known_hosts = match &cfg.known_hosts_file {
            Some(path) => {
                let content = match fs::read_to_string(path) {
                    Ok(text) => text,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
                    Err(error) => {
                        return Err(SdkError::Internal(format!(
                            "cannot read known_hosts file `{}`: {error}",
                            path.display()
                        )));
                    }
                };
                Arc::new(
                    KnownHostsStore::parse_user_known_hosts(&content)
                        .map_err(|error| SdkError::Internal(error.to_string()))?,
                )
            }
            None => Arc::clone(&cfg.known_hosts),
        };
        let mut transfer = SshFileTransfer::new(Arc::clone(&cfg.transport), known_hosts);
        if let Some(ssh_cfg) = &cfg.ssh_config {
            transfer = transfer.with_ssh_config(Arc::clone(ssh_cfg));
        }
        Ok(transfer)
    }

    fn check_allowed_host(&self, host: &str, port: u16) -> Result<(), SdkError> {
        let Some(allowed) = &self.ssh_tool.config().allowed_hosts else {
            return Ok(());
        };
        let permitted = allowed.iter().any(|entry| {
            parse_ssh_destination(entry).is_ok_and(|dest| {
                dest.username.is_none()
                    && dest.host.eq_ignore_ascii_case(host)
                    && dest.port.unwrap_or(22) == port
            })
        });
        if permitted {
            Ok(())
        } else {
            Err(SdkError::CapabilityDenied(format!(
                "remote SSH host `{host}:{port}` is not listed in `ssh_hosts`"
            )))
        }
    }

    fn remote_capabilities(&self, raw_path: &str) -> Result<Vec<CapabilitySpec>, SdkError> {
        let transfer = self.build_transfer()?;
        let open_sessions = self.ssh_tool.open_session_endpoints();
        let (_tramp, resolved) = transfer
            .resolve_location(raw_path, &open_sessions)
            .map_err(|error| SdkError::InvalidArgument(error.to_string()))?;
        let ep = &resolved.endpoint;
        self.check_allowed_host(&ep.host, ep.port)?;

        let ssh_handle =
            ResourceHandleId::new("ssh").map_err(|error| SdkError::Internal(error.to_string()))?;
        let mut caps = vec![
            CapabilitySpec::ProcessSpawn {
                allowed_program_handles: vec![ssh_handle],
                allow_network: true,
            },
            CapabilitySpec::NetworkConnect {
                origin: format!("ssh://{}:{}", ep.host, ep.port),
                protocol: NetworkProtocol::Tcp,
                redirect_policy: RedirectPolicy::DenyAll,
            },
        ];
        for hop in &resolved.proxy_jump {
            self.check_allowed_host(&hop.host, hop.port)?;
            caps.push(CapabilitySpec::NetworkConnect {
                origin: format!("ssh://{}:{}", hop.host, hop.port),
                protocol: NetworkProtocol::Tcp,
                redirect_policy: RedirectPolicy::DenyAll,
            });
        }
        Ok(caps)
    }

    async fn execute_remote(
        &self,
        raw_path: &str,
        invocation: ToolInvocation,
        mut ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, SdkError> {
        let transfer = self.build_transfer()?;
        let open_sessions = self.ssh_tool.open_session_endpoints();
        let (_tramp, resolved) = transfer
            .resolve_location(raw_path, &open_sessions)
            .map_err(|error| SdkError::InvalidArgument(error.to_string()))?;
        self.check_allowed_host(&resolved.endpoint.host, resolved.endpoint.port)?;
        for hop in &resolved.proxy_jump {
            self.check_allowed_host(&hop.host, hop.port)?;
        }

        let auth = AuthMethod::Agent;
        match self.op {
            SshUriOp::ReadFile => {
                let max_bytes = invocation
                    .arguments_json
                    .get("max_bytes")
                    .and_then(Value::as_u64)
                    .and_then(|val| usize::try_from(val).ok());
                let result = transfer
                    .read_cas(
                        raw_path,
                        &open_sessions,
                        &auth,
                        max_bytes,
                        &invocation.granted_capabilities,
                        &mut ctx.cancel,
                    )
                    .await
                    .map_err(|error| SdkError::Internal(error.to_string()))?;
                let text = result
                    .text_utf8()
                    .map_err(|error| SdkError::Internal(error.to_string()))?
                    .to_owned();
                Ok(ToolOutput {
                    content_blocks: vec![ContentBlock::Text { text }],
                    details_json: json!({
                        "remote_path": result.remote_path,
                        "sha256": result.sha256.as_hex(),
                        "bytes": result.bytes.len(),
                        "truncated": result.truncated,
                        "transport": "ssh",
                    }),
                    is_error: false,
                    artifacts: Vec::new(),
                })
            }
            SshUriOp::WriteFile => {
                let content = invocation
                    .arguments_json
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        SdkError::InvalidArgument(
                            "write_file requires string `content` for remote ssh:// / TRAMP writes"
                                .to_owned(),
                        )
                    })?;
                let result = transfer
                    .write(
                        raw_path,
                        &open_sessions,
                        &auth,
                        content.as_bytes(),
                        &invocation.granted_capabilities,
                        &mut ctx.cancel,
                    )
                    .await
                    .map_err(|error| SdkError::Internal(error.to_string()))?;
                Ok(ToolOutput {
                    content_blocks: vec![ContentBlock::Text {
                        text: format!(
                            "Wrote {} bytes to `{}` (sha256={}).",
                            result.bytes_written,
                            result.remote_path,
                            result.sha256.as_hex()
                        ),
                    }],
                    details_json: json!({
                        "remote_path": result.remote_path,
                        "bytes_written": result.bytes_written,
                        "sha256": result.sha256.as_hex(),
                        "transport": "ssh",
                    }),
                    is_error: false,
                    artifacts: Vec::new(),
                })
            }
            SshUriOp::ListDir => {
                let entries = transfer
                    .list_dir(
                        raw_path,
                        &open_sessions,
                        &auth,
                        &invocation.granted_capabilities,
                        &mut ctx.cancel,
                    )
                    .await
                    .map_err(|error| SdkError::Internal(error.to_string()))?;
                let text = if entries.is_empty() {
                    "(empty remote directory)".to_owned()
                } else {
                    entries
                        .iter()
                        .map(|entry| format!("{:?}\t{}", entry.kind, entry.name))
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                Ok(ToolOutput {
                    content_blocks: vec![ContentBlock::Text { text }],
                    details_json: json!({
                        "path": raw_path,
                        "entries": entries,
                        "transport": "ssh",
                    }),
                    is_error: false,
                    artifacts: Vec::new(),
                })
            }
        }
    }
}

#[async_trait]
impl Tool for SshUriFileTool {
    fn descriptor(&self) -> ToolDescriptor {
        self.inner.descriptor()
    }

    fn invocation_capabilities(&self, arguments: &Value) -> Result<Vec<CapabilitySpec>, SdkError> {
        if let Some(raw_path) = Self::remote_path_from_args(arguments) {
            return self.remote_capabilities(raw_path);
        }
        self.inner.invocation_capabilities(arguments)
    }

    fn invocation_footprint(&self, arguments: &Value) -> Option<ConflictFootprint> {
        if Self::remote_path_from_args(arguments).is_some() {
            return None;
        }
        self.inner.invocation_footprint(arguments)
    }

    async fn execute(
        &self,
        invocation: ToolInvocation,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, SdkError> {
        if let Some(raw_path) = Self::remote_path_from_args(&invocation.arguments_json) {
            let owned = raw_path.to_owned();
            return self.execute_remote(&owned, invocation, ctx).await;
        }
        self.inner.execute(invocation, ctx).await
    }
}

#[cfg(test)]
mod tests {
    use oms_contracts::{
        ApprovalSeverity, FsConstraints, MountMode, SchedulingClass, SpeculationClass,
        ToolDescriptor,
    };
    use oms_tool_ssh::SshToolConfig;

    use super::*;

    struct DummyLocalFileTool;

    #[async_trait]
    impl Tool for DummyLocalFileTool {
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                tool_id: "read_file".to_owned(),
                description: "Read local file".to_owned(),
                input_schema_json: json!({"type": "object"}),
                scheduling_class: SchedulingClass::Read,
                conflict_footprint: None,
                approval_severity: ApprovalSeverity::Low,
                speculation_class: SpeculationClass::None,
                mount_mode: MountMode::LazyXdev,
                required_capabilities: Vec::new(),
            }
        }

        fn invocation_capabilities(
            &self,
            _arguments: &Value,
        ) -> Result<Vec<CapabilitySpec>, SdkError> {
            Ok(vec![CapabilitySpec::FsRead {
                root_handle: ResourceHandleId::new("workspace").unwrap(),
                subpath: None,
                constraints: FsConstraints::default(),
            }])
        }

        async fn execute(
            &self,
            _invocation: ToolInvocation,
            _ctx: ToolExecutionContext,
        ) -> Result<ToolOutput, SdkError> {
            Ok(ToolOutput {
                content_blocks: vec![ContentBlock::Text {
                    text: "local".to_owned(),
                }],
                details_json: json!({}),
                is_error: false,
                artifacts: Vec::new(),
            })
        }
    }

    #[test]
    fn remote_ssh_and_tramp_paths_require_ssh_hosts_and_network_capabilities() {
        let mut cfg = SshToolConfig::new(std::env::temp_dir());
        cfg.allowed_hosts = Some(vec!["allowed.example.com".to_owned()]);
        let ssh_tool = Arc::new(SshTool::new(cfg));
        let wrapped =
            SshUriFileTool::new(Arc::new(DummyLocalFileTool), ssh_tool, SshUriOp::ReadFile);

        let local_caps = wrapped
            .invocation_capabilities(&json!({"path": "Cargo.toml"}))
            .unwrap();
        assert!(matches!(local_caps[0], CapabilitySpec::FsRead { .. }));

        let remote_caps = wrapped
            .invocation_capabilities(&json!({"path": "/ssh:alice@allowed.example.com:/etc/hosts"}))
            .unwrap();
        assert!(remote_caps.iter().any(|cap| matches!(
            cap,
            CapabilitySpec::NetworkConnect { origin, .. } if origin == "ssh://allowed.example.com:22"
        )));

        let denied = wrapped
            .invocation_capabilities(&json!({"path": "ssh://denied.example.com/etc/hosts"}))
            .unwrap_err();
        assert!(
            matches!(denied, SdkError::CapabilityDenied(_)),
            "{denied:?}"
        );
    }
}
