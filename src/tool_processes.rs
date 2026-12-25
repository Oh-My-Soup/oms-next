//! Language servers, debug adapters, and managed browsers that built-in tools keep running
//! between calls.

#[cfg(any(feature = "tool-browser", feature = "tool-dap", feature = "tool-lsp"))]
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

    /// End the authority of `session_id`: kill its language servers and debug adapters, and refuse
    /// to start new ones for it. Then stop those that are left.
    ///
    /// # Errors
    ///
    /// If a process could not be killed. All others are still stopped.
    #[cfg_attr(
        not(any(feature = "tool-browser", feature = "tool-dap", feature = "tool-lsp")),
        expect(
            unused_variables,
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            reason = "without these tools there is nothing to stop"
        )
    )]
    pub(crate) async fn end_session(&self, session_id: SessionId) -> Result<(), String> {
        #[cfg_attr(
            not(any(feature = "tool-browser", feature = "tool-dap", feature = "tool-lsp")),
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
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}
