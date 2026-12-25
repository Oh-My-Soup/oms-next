//! Language servers, debug adapters, managed browsers, and confined MCP servers that built-in
//! tools keep running between calls.

#[cfg(any(
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-lsp",
    feature = "tool-mcp-bridge"
))]
use std::sync::Arc;

use oms_contracts::SessionId;

/// The built-in tools that start long-running processes. Empty if none of them is active.
#[derive(Clone, Default)]
pub(crate) struct ToolProcesses {
    #[cfg(feature = "tool-lsp")]
    language_servers: Option<Arc<oms_tool_lsp::LspTool>>,
    #[cfg(feature = "tool-dap")]
    debug_adapters: Option<Arc<oms_tool_dap::DapTool>>,
    #[cfg(feature = "tool-browser")]
    browser_supervisor: Option<Arc<tokio::sync::Mutex<oms_tool_browser::BrowserSupervisor>>>,
    #[cfg(feature = "tool-mcp-bridge")]
    mcp_principals: Vec<Arc<oms_tool_mcp_bridge::McpServerPrincipal>>,
}

impl ToolProcesses {
    #[cfg(feature = "tool-lsp")]
    pub(crate) fn watch_language_servers(&mut self, tool: Arc<oms_tool_lsp::LspTool>) {
        self.language_servers = Some(tool);
    }

    #[cfg(all(feature = "middleware-core", feature = "tool-lsp"))]
    pub(crate) fn language_servers(&self) -> Option<Arc<oms_tool_lsp::LspTool>> {
        self.language_servers.clone()
    }

    #[cfg(feature = "tool-dap")]
    pub(crate) fn watch_debug_adapters(&mut self, tool: Arc<oms_tool_dap::DapTool>) {
        self.debug_adapters = Some(tool);
    }

    #[cfg(feature = "tool-browser")]
    pub(crate) fn watch_browser(
        &mut self,
        supervisor: Arc<tokio::sync::Mutex<oms_tool_browser::BrowserSupervisor>>,
    ) {
        self.browser_supervisor = Some(supervisor);
    }

    #[cfg(feature = "tool-mcp-bridge")]
    pub(crate) fn watch_mcp_principal(
        &mut self,
        principal: Arc<oms_tool_mcp_bridge::McpServerPrincipal>,
    ) {
        self.mcp_principals.push(principal);
    }

    /// End the authority of `session_id`: kill its language servers, debug adapters, managed
    /// browsers, and confined MCP servers, and refuse to start new ones for it. Then stop those
    /// that are left.
    ///
    /// # Errors
    ///
    /// If a process could not be killed. All others are still stopped.
    #[cfg_attr(
        not(any(
            feature = "tool-dap",
            feature = "tool-lsp",
            feature = "tool-mcp-bridge"
        )),
        expect(
            unused_variables,
            reason = "only lsp, dap, and mcp-bridge track per-session handles"
        )
    )]
    #[cfg_attr(
        not(any(
            feature = "tool-browser",
            feature = "tool-dap",
            feature = "tool-lsp",
            feature = "tool-mcp-bridge"
        )),
        expect(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            reason = "without these tools there is nothing to stop"
        )
    )]
    pub(crate) async fn end_session(&self, session_id: SessionId) -> Result<(), String> {
        #[cfg_attr(
            not(any(
                feature = "tool-browser",
                feature = "tool-dap",
                feature = "tool-lsp",
                feature = "tool-mcp-bridge"
            )),
            expect(unused_mut, reason = "only these tools can fail to stop a process")
        )]
        let mut errors: Vec<String> = Vec::new();
        #[cfg(feature = "tool-lsp")]
        if let Some(tool) = &self.language_servers {
            if let Err(error) = tool.revoke_session(session_id).await {
                errors.push(format!("language server shutdown failed: {error}"));
            }
            tool.shutdown_all().await;
        }
        #[cfg(feature = "tool-dap")]
        if let Some(tool) = &self.debug_adapters {
            if let Err(error) = tool.revoke_session(session_id).await {
                errors.push(format!("debug adapter shutdown failed: {error}"));
            }
            tool.shutdown_all().await;
        }
        #[cfg(feature = "tool-browser")]
        if let Some(supervisor) = &self.browser_supervisor {
            if let Err(error) = supervisor.lock().await.shutdown().await {
                errors.push(format!("browser supervisor shutdown failed: {error}"));
            }
        }
        #[cfg(feature = "tool-mcp-bridge")]
        for principal in &self.mcp_principals {
            if principal.session_id == session_id {
                if let Err(error) = principal.revoke_parent().await {
                    errors.push(format!(
                        "MCP server `{}` shutdown failed: {error}",
                        principal.server_id
                    ));
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}
