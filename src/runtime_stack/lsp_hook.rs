//! Live LSP post-edit writethrough hook (`PostEditDiagnosticsHook`) bridging
//! `oms-middleware-core`'s [`LspWritethroughMiddleware`] to the session's confined
//! `oms-tool-lsp` [`LspTool`].

#![forbid(unsafe_code)]

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use oms_contracts::{
    CapabilitySpec, ConflictFootprint, ModuleIdentity, ToolDescriptor, ToolInvocation, ToolOutput,
};
use oms_middleware_core::{
    LspWritethroughConfig, LspWritethroughMiddleware, PostEditDiagnostic,
    PostEditDiagnosticSeverity, PostEditDiagnosticsHook, PostEditDiagnosticsReport,
    PostEditFileTarget,
};
use oms_sdk::{
    CancelSignal, EarlierSettled, HostCapProxy, ProgressReporter, SdkError, Tool,
    ToolExecutionContext,
};
use oms_tool_lsp::{DiagnosticSeverity, FileDiagnosticsSnapshot, LspTool};
use serde_json::{Value, json};

/// Queries the session's active [`LspTool`] for fresh diagnostics after file-mutating tool calls.
pub(super) struct LiveLspDiagnosticsHook {
    lsp_tool: Arc<LspTool>,
    host_caps: Arc<dyn HostCapProxy>,
}

impl LiveLspDiagnosticsHook {
    pub(super) fn new(lsp_tool: Arc<LspTool>, host_caps: Arc<dyn HostCapProxy>) -> Self {
        Self {
            lsp_tool,
            host_caps,
        }
    }
}

#[async_trait]
impl PostEditDiagnosticsHook for LiveLspDiagnosticsHook {
    async fn on_files_edited(
        &self,
        targets: &[PostEditFileTarget],
    ) -> Result<Vec<PostEditDiagnosticsReport>, SdkError> {
        let mut reports = Vec::with_capacity(targets.len());
        for target in targets {
            let args = json!({
                "op": "diagnostics",
                "file": target.path,
            });
            let Ok(granted) = self.lsp_tool.invocation_capabilities(&args) else {
                continue;
            };
            // Only a server that already runs is asked. Starting one needs an approval of its own,
            // which the approval of the edit does not include.
            let starts_a_server = granted
                .iter()
                .any(|capability| !matches!(capability, CapabilitySpec::FsRead { .. }));
            if starts_a_server {
                continue;
            }

            let invocation = ToolInvocation {
                logical_call_id: target.logical_call_id,
                tool_id: "lsp".to_owned(),
                arguments_json: args,
                binding: None,
                granted_capabilities: granted,
                session_id: target.session_id,
                branch_id: target.branch_id,
                turn_id: target.turn_id,
            };
            let ctx = ToolExecutionContext {
                host_caps: Arc::clone(&self.host_caps),
                // The edit drops this call when it is cancelled, which the tool allows at any time.
                cancel: CancelSignal::never(),
                progress: ProgressReporter::noop(target.logical_call_id),
                earlier_settled: EarlierSettled::hidden(),
            };
            let Ok(output) = self.lsp_tool.execute(invocation, ctx).await else {
                continue;
            };
            if output.is_error {
                continue;
            }
            let Some(files_val) = output.details_json.get("files") else {
                continue;
            };
            let Ok(snapshots) =
                serde_json::from_value::<Vec<FileDiagnosticsSnapshot>>(files_val.clone())
            else {
                continue;
            };
            for snap in snapshots {
                let diagnostics = snap
                    .diagnostics
                    .into_iter()
                    .map(|diag| PostEditDiagnostic {
                        relative_path: snap.relative_path.clone(),
                        line: diag.range.start.line.saturating_add(1),
                        column: diag.range.start.character.saturating_add(1),
                        severity: map_severity(diag.severity),
                        source: diag.source,
                        code: diag
                            .code
                            .map(|val| val.as_str().map_or_else(|| val.to_string(), str::to_owned)),
                        message: diag.message,
                    })
                    .collect();
                reports.push(PostEditDiagnosticsReport::from_diagnostics(
                    snap.relative_path,
                    diagnostics,
                ));
            }
        }
        Ok(reports)
    }
}

const fn map_severity(severity: Option<DiagnosticSeverity>) -> PostEditDiagnosticSeverity {
    match severity {
        Some(DiagnosticSeverity::Error) => PostEditDiagnosticSeverity::Error,
        Some(DiagnosticSeverity::Warning) => PostEditDiagnosticSeverity::Warning,
        Some(DiagnosticSeverity::Information) | None => PostEditDiagnosticSeverity::Information,
        Some(DiagnosticSeverity::Hint) => PostEditDiagnosticSeverity::Hint,
    }
}

/// Construct a [`LspWritethroughMiddleware`] backed by the session's live [`LspTool`].
pub(super) fn build_lsp_writethrough_middleware(
    module_identity: ModuleIdentity,
    lsp_tool: Arc<LspTool>,
    host_caps: Arc<dyn HostCapProxy>,
) -> Arc<LspWritethroughMiddleware> {
    let hook = Arc::new(LiveLspDiagnosticsHook::new(lsp_tool, host_caps));
    Arc::new(LspWritethroughMiddleware::new(
        module_identity,
        hook,
        lsp_writethrough_config(),
    ))
}

fn lsp_writethrough_config() -> LspWritethroughConfig {
    let mut config = LspWritethroughConfig::default();
    config.edit_tool_ids.insert("ast_edit".to_owned());
    config
}

/// Tool decorator triggering [`LspWritethroughMiddleware::after_tool_completed`] after mutating
/// file tool calls so fresh diagnostics are immediately queued for the next turn's prompt.
pub(super) struct PostEditWritethroughTool {
    inner: Arc<dyn Tool>,
    middleware: Arc<OnceLock<Arc<LspWritethroughMiddleware>>>,
}

impl PostEditWritethroughTool {
    pub(super) fn wrap_if_edit_tool(
        tool: Arc<dyn Tool>,
        middleware: Arc<OnceLock<Arc<LspWritethroughMiddleware>>>,
    ) -> Arc<dyn Tool> {
        let tool_id = tool.descriptor().tool_id;
        if matches!(
            tool_id.as_str(),
            "edit" | "write_file" | "write" | "ast_edit" | "patch_file" | "apply_patch"
        ) {
            Arc::new(Self {
                inner: tool,
                middleware,
            })
        } else {
            tool
        }
    }
}

#[async_trait]
impl Tool for PostEditWritethroughTool {
    fn descriptor(&self) -> ToolDescriptor {
        self.inner.descriptor()
    }

    fn invocation_capabilities(&self, arguments: &Value) -> Result<Vec<CapabilitySpec>, SdkError> {
        self.inner.invocation_capabilities(arguments)
    }

    fn invocation_footprint(&self, arguments: &Value) -> Option<ConflictFootprint> {
        self.inner.invocation_footprint(arguments)
    }

    async fn execute(
        &self,
        invocation: ToolInvocation,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, SdkError> {
        let mut cancel = ctx.cancel.clone();
        let output = self.inner.execute(invocation.clone(), ctx).await?;
        let Some(middleware) = self.middleware.get().filter(|_| !output.is_error) else {
            return Ok(output);
        };

        // The edit is on disk now, so neither a cancel nor a failed query changes its result.
        tokio::select! {
            biased;
            () = cancel.cancelled() => {}
            _ = middleware.after_tool_completed(&invocation, &output) => {}
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use oms_contracts::{BranchId, LogicalCallId, SessionId, TurnId};
    use oms_security_runtime::{ConfinedFsCapBroker, LiveEpochFence};
    use oms_tool_lsp::{LanguageServer, LspExecutionMode, LspToolConfig};

    use super::*;

    #[test]
    fn lsp_writethrough_config_includes_ast_edit_and_standard_edit_tools() {
        let cfg = lsp_writethrough_config();
        assert!(cfg.edit_tool_ids.contains("ast_edit"));
        assert!(cfg.edit_tool_ids.contains("edit"));
        assert!(cfg.edit_tool_ids.contains("write_file"));
    }

    /// The approval of an edit does not include running a program without a sandbox.
    #[tokio::test]
    async fn an_edit_never_starts_a_language_server() {
        let dir = std::env::temp_dir().join(format!("oms-next-lsp-hook-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("main.rs"), "fn main() {}\n").unwrap();
        let marker = dir.join("started");
        let (program, args) = if cfg!(windows) {
            let root = std::env::var("SystemRoot").unwrap();
            (
                format!("{root}\\System32\\cmd.exe"),
                vec!["/C".to_owned(), "type nul > started".to_owned()],
            )
        } else {
            (
                "/bin/sh".to_owned(),
                vec!["-c".to_owned(), ": > started".to_owned()],
            )
        };
        let config = LspToolConfig::new(&dir).with_language_server(LanguageServer {
            program: program.into(),
            args,
            languages: vec!["rust".to_owned()],
            execution_mode: LspExecutionMode::CleanEnvProcess,
            env: None,
        });
        let lsp_tool = Arc::new(LspTool::new(config));
        let host_caps = Arc::new(ConfinedFsCapBroker::new(LiveEpochFence::initial()));
        let hook = LiveLspDiagnosticsHook::new(Arc::clone(&lsp_tool), host_caps.clone());

        let target = PostEditFileTarget {
            session_id: SessionId::new(1),
            branch_id: BranchId::initial(),
            turn_id: TurnId::new(1),
            logical_call_id: LogicalCallId::new(1),
            tool_id: "edit".to_owned(),
            path: "main.rs".to_owned(),
        };
        assert_eq!(hook.on_files_edited(&[target]).await.unwrap(), []);
        assert!(!marker.exists());

        // A call of the tool itself starts the server, so the hook had something to start.
        let arguments = json!({"op": "diagnostics", "file": "main.rs"});
        let invocation = ToolInvocation {
            logical_call_id: LogicalCallId::new(2),
            tool_id: "lsp".to_owned(),
            granted_capabilities: lsp_tool.invocation_capabilities(&arguments).unwrap(),
            arguments_json: arguments,
            binding: None,
            session_id: SessionId::new(1),
            branch_id: BranchId::initial(),
            turn_id: TurnId::new(1),
        };
        let ctx = ToolExecutionContext {
            host_caps,
            cancel: CancelSignal::never(),
            progress: ProgressReporter::noop(LogicalCallId::new(2)),
            earlier_settled: EarlierSettled::hidden(),
        };
        let answer = lsp_tool.execute(invocation, ctx).await;
        assert!(answer.is_err() || answer.is_ok_and(|output| output.is_error));
        assert!(marker.exists());
        lsp_tool.shutdown_all().await;
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
