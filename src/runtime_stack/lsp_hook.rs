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
        let output = self.inner.execute(invocation.clone(), ctx).await?;
        if !output.is_error {
            if let Some(middleware) = self.middleware.get() {
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "post-edit LSP writethrough is fail-open and never fails an already-committed edit"
                )]
                let _ = middleware.after_tool_completed(&invocation, &output).await;
            }
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lsp_writethrough_config_includes_ast_edit_and_standard_edit_tools() {
        let cfg = lsp_writethrough_config();
        assert!(cfg.edit_tool_ids.contains("ast_edit"));
        assert!(cfg.edit_tool_ids.contains("edit"));
        assert!(cfg.edit_tool_ids.contains("write_file"));
    }
}
