//! Registers the tools of a session: the packs that are compiled in, and modules from a store.

use std::{collections::BTreeSet, path::Path, sync::Arc};

use oms_contracts::{AuthorizationDomain, ExecutionContextScope, PolicyEpoch};
use oms_runtime::{ToolHost, ToolRegistry, WasmComponentConfig};
use oms_security_runtime::ConfinedFsCapBroker;
use oms_store::StoreManager;

use super::normalize_tool_pack_name;
#[cfg(any(
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-lsp",
    feature = "tool-shell",
    feature = "tool-ssh"
))]
use crate::tool_config;
use crate::{
    config::{OmsNextConfig, OmsResult, ToolPackPreset},
    tool_processes::ToolProcesses,
};

/// Goes into the module digest of the tools that are compiled in.
const BUILD_IDENTITY: &str = concat!("oms-next ", env!("CARGO_PKG_VERSION"));

/// Assembled static + dynamic confined tool registry and supervisor host.
pub struct AssembledTools {
    pub registry: ToolRegistry,
    pub host: ToolHost,
    /// Must be ended together with the session.
    pub processes: ToolProcesses,
    pub active_tool_ids: Vec<String>,
    pub skipped_notices: Vec<String>,
}

fn requested_tool_packs(
    preset: &ToolPackPreset,
    skipped_notices: &mut Vec<String>,
) -> Vec<&'static str> {
    match preset {
        ToolPackPreset::None => Vec::new(),
        ToolPackPreset::Safe => vec!["files", "board"],
        ToolPackPreset::Standard => vec!["files", "edit", "board", "shell"],
        ToolPackPreset::Full => vec![
            "files",
            "edit",
            "board",
            "shell",
            "lsp",
            "dap",
            "re-disasm",
            "ssh",
            "browser",
            "desktop",
            "mcp",
        ],
        ToolPackPreset::Custom(items) => {
            let mut seen = BTreeSet::new();
            let mut out = Vec::new();
            for raw in items {
                match normalize_tool_pack_name(raw) {
                    Some(canonical) => {
                        if seen.insert(canonical) {
                            out.push(canonical);
                        }
                    }
                    None => {
                        skipped_notices.push(format!(
                            "Ignored unknown tool pack `{raw}` in custom tool list."
                        ));
                    }
                }
            }
            out
        }
    }
}

/// Assemble compiled static tools matching `preset` plus any explicit and authorized active
/// OS-confined modules installed in `store_mgr`.
///
/// `automatic_approval` says that nobody is asked before a call runs.
#[allow(
    unused_variables,
    unused_mut,
    clippy::too_many_arguments,
    reason = "some parameters are used only by feature-gated tool packs; the public signature takes each assembly input separately"
)]
pub async fn assemble_tools(
    preset: &ToolPackPreset,
    workspace: &Path,
    expose_workspace_root: bool,
    data_dir: &Path,
    store_mgr: &StoreManager,
    context_scope: &ExecutionContextScope,
    policy_epoch: PolicyEpoch,
    auth_domain: &AuthorizationDomain,
    fs_broker: Arc<ConfinedFsCapBroker>,
    explicit_store_modules: &[String],
    cfg: &OmsNextConfig,
    automatic_approval: bool,
) -> OmsResult<AssembledTools> {
    let mut registry = ToolRegistry::new();
    registry.watch_grants(store_mgr.grant_store().clone());
    registry.set_build_identity(BUILD_IDENTITY);
    let mut host = ToolHost::new();
    let mut processes = ToolProcesses::default();
    let mut skipped_notices = Vec::new();

    let requested = requested_tool_packs(preset, &mut skipped_notices);
    #[cfg(feature = "tool-edit")]
    let edit_requested = requested.contains(&"edit") && expose_workspace_root;
    #[cfg(feature = "tool-edit")]
    let shared_edit_store = edit_requested.then(oms_tool_edit::EditStore::new);

    for pack in requested {
        match pack {
            "files" => {
                #[cfg(feature = "tool-files")]
                {
                    if expose_workspace_root {
                        #[cfg(feature = "tool-edit")]
                        let read_tool: Arc<dyn oms_sdk::Tool> = if let Some(ref edit_store) =
                            shared_edit_store
                        {
                            let store_for_obs = edit_store.clone();
                            Arc::new(
                                oms_tool_files::ObservableReadFileTool::new()
                                    .with_default_hashline(true)
                                    .with_observer(Arc::new(move |path, lf_text, displayed| {
                                        store_for_obs.record_read(path, lf_text, displayed);
                                    })),
                            )
                        } else {
                            Arc::new(oms_tool_files::ReadFileTool)
                        };
                        #[cfg(not(feature = "tool-edit"))]
                        let read_tool: Arc<dyn oms_sdk::Tool> =
                            Arc::new(oms_tool_files::ReadFileTool);

                        registry.register_static(read_tool).map_err(|error| {
                            format!("failed registering read_file tool: {error}")
                        })?;
                        registry
                            .register_static(
                                Arc::new(oms_tool_files::ListDirTool) as Arc<dyn oms_sdk::Tool>
                            )
                            .map_err(|error| {
                                format!("failed registering list_dir tool: {error}")
                            })?;
                    } else {
                        skipped_notices.push(
                            "Skipped `files` (`read_file`, `list_dir`): launched from `$HOME`, which is protected from exposure as an unrestricted workspace root; launch inside a project directory to enable workspace file tools."
                                .to_owned(),
                        );
                    }
                }
                #[cfg(not(feature = "tool-files"))]
                {
                    skipped_notices.push(crate::modules::format_enable_hint(
                        "tool-files",
                        Some("oms/tool-files"),
                    ));
                }
            }
            "edit" => {
                #[cfg(feature = "tool-edit")]
                {
                    if expose_workspace_root {
                        let edit_tool = match &shared_edit_store {
                            Some(store) => {
                                oms_tool_edit::HashlineEditTool::with_store(store.clone())
                            }
                            None => oms_tool_edit::HashlineEditTool::new(),
                        };
                        registry
                            .register_static(Arc::new(edit_tool) as Arc<dyn oms_sdk::Tool>)
                            .map_err(|error| format!("failed registering edit tool: {error}"))?;
                    } else {
                        skipped_notices.push(
                            "Skipped `edit` (hashline): launched from `$HOME`, which is protected from workspace file writes; launch inside a project directory to enable `edit`."
                                .to_owned(),
                        );
                    }
                }
                #[cfg(not(feature = "tool-edit"))]
                {
                    skipped_notices.push(crate::modules::format_enable_hint(
                        "tool-edit",
                        Some("oms/tool-edit"),
                    ));
                }
            }
            "board" => {
                #[cfg(feature = "tool-board")]
                {
                    let beads_tool = oms_tool_board::BeadsToolExecutor::new(workspace);
                    registry
                        .register_static(Arc::new(beads_tool) as Arc<dyn oms_sdk::Tool>)
                        .map_err(|error| format!("failed registering beads tool: {error}"))?;

                    let mut board_cfg =
                        oms_tool_board::BoardStoreConfig::new(data_dir.join("board.sqlite"));
                    if expose_workspace_root {
                        board_cfg = board_cfg.with_workspace_root(workspace);
                    }
                    let board_store =
                        oms_tool_board::BoardStore::open(board_cfg).map_err(|error| {
                            format!(
                                "failed opening board store `{}`: {error}",
                                data_dir.join("board.sqlite").display()
                            )
                        })?;
                    let board_tool = oms_tool_board::BoardToolExecutor::new(board_store);
                    registry
                        .register_static(Arc::new(board_tool) as Arc<dyn oms_sdk::Tool>)
                        .map_err(|error| format!("failed registering board tool: {error}"))?;
                }
                #[cfg(not(feature = "tool-board"))]
                {
                    skipped_notices.push(crate::modules::format_enable_hint(
                        "tool-board",
                        Some("oms/tool-board"),
                    ));
                }
            }
            "shell" => {
                #[cfg(feature = "tool-shell")]
                {
                    if expose_workspace_root {
                        let config = tool_config::shell_config(cfg, workspace, automatic_approval);
                        // The tool stays, so that a call tells the model the reason too.
                        if let Err(problem) = config.check_shell() {
                            skipped_notices.push(problem);
                        } else if let Some(notice) = cfg.missing_shell_sandbox_notice() {
                            skipped_notices.push(notice.to_owned());
                        }
                        let shell_tool = oms_tool_shell::ShellTool::new(config);
                        registry
                            .register_static(Arc::new(shell_tool) as Arc<dyn oms_sdk::Tool>)
                            .map_err(|error| format!("failed registering shell tool: {error}"))?;
                    } else {
                        skipped_notices.push(
                            "Skipped `shell`: launched from `$HOME`, which is protected from workspace shell execution; launch inside a project directory to enable `shell`."
                                .to_owned(),
                        );
                    }
                }
                #[cfg(not(feature = "tool-shell"))]
                {
                    skipped_notices.push(crate::modules::format_enable_hint(
                        "tool-shell",
                        Some("oms/tool-shell"),
                    ));
                }
            }
            "lsp" => {
                #[cfg(feature = "tool-lsp")]
                {
                    if expose_workspace_root {
                        let lsp_tool =
                            Arc::new(oms_tool_lsp::LspTool::new(tool_config::lsp_config(
                                cfg,
                                workspace,
                                automatic_approval,
                                &mut skipped_notices,
                            )));
                        processes.watch_language_servers(Arc::clone(&lsp_tool));
                        registry
                            .register_static(lsp_tool as Arc<dyn oms_sdk::Tool>)
                            .map_err(|error| format!("failed registering lsp tool: {error}"))?;
                    } else {
                        skipped_notices.push(
                            "Skipped `lsp`: disabled while launched from `$HOME`.".to_owned(),
                        );
                    }
                }
                #[cfg(not(feature = "tool-lsp"))]
                {
                    skipped_notices.push(crate::modules::format_enable_hint(
                        "tool-lsp",
                        Some("oms/tool-lsp"),
                    ));
                }
            }
            "dap" => {
                #[cfg(feature = "tool-dap")]
                {
                    if expose_workspace_root {
                        let dap_tool =
                            Arc::new(oms_tool_dap::DapTool::new(tool_config::dap_config(
                                cfg,
                                workspace,
                                automatic_approval,
                                &mut skipped_notices,
                            )));
                        processes.watch_debug_adapters(Arc::clone(&dap_tool));
                        registry
                            .register_static(dap_tool as Arc<dyn oms_sdk::Tool>)
                            .map_err(|error| format!("failed registering dap tool: {error}"))?;
                    } else {
                        skipped_notices.push(
                            "Skipped `dap`: disabled while launched from `$HOME`.".to_owned(),
                        );
                    }
                }
                #[cfg(not(feature = "tool-dap"))]
                {
                    skipped_notices.push(crate::modules::format_enable_hint(
                        "tool-dap",
                        Some("oms/tool-dap"),
                    ));
                }
            }
            "re-disasm" => {
                #[cfg(feature = "tool-re-disasm")]
                {
                    if expose_workspace_root {
                        let disasm_tool = oms_tool_re_disasm::DisasmTool::new(
                            oms_tool_re_disasm::DisasmToolConfig::new(workspace),
                        );
                        registry
                            .register_static(Arc::new(disasm_tool) as Arc<dyn oms_sdk::Tool>)
                            .map_err(|error| format!("failed registering disasm tool: {error}"))?;
                    } else {
                        skipped_notices.push(
                            "Skipped `re-disasm`: disabled while launched from `$HOME`.".to_owned(),
                        );
                    }
                }
                #[cfg(not(feature = "tool-re-disasm"))]
                {
                    skipped_notices.push(crate::modules::format_enable_hint(
                        "tool-re-disasm",
                        Some("oms/tool-re-disasm"),
                    ));
                }
            }
            "ssh" => {
                #[cfg(feature = "tool-ssh")]
                {
                    let ssh_tool = oms_tool_ssh::SshTool::new(tool_config::ssh_config(
                        cfg,
                        workspace,
                        automatic_approval,
                        &mut skipped_notices,
                    ));
                    registry
                        .register_static(Arc::new(ssh_tool) as Arc<dyn oms_sdk::Tool>)
                        .map_err(|error| format!("failed registering ssh tool: {error}"))?;
                }
                #[cfg(not(feature = "tool-ssh"))]
                {
                    skipped_notices.push(crate::modules::format_enable_hint(
                        "tool-ssh",
                        Some("oms/tool-ssh"),
                    ));
                }
            }
            "browser" => {
                #[cfg(feature = "tool-browser")]
                {
                    let cdp_url = std::env::var("OMS_BROWSER_CDP_URL")
                        .ok()
                        .map(|value| value.trim().to_owned())
                        .filter(|value| !value.is_empty());
                    if let Some(url) = cdp_url {
                        let browser_tool =
                            oms_tool_browser::BrowserTool::new(tool_config::browser_config(
                                cfg,
                                url,
                                automatic_approval,
                                &mut skipped_notices,
                            ));
                        registry
                            .register_static(Arc::new(browser_tool) as Arc<dyn oms_sdk::Tool>)
                            .map_err(|error| format!("failed registering browser tool: {error}"))?;
                    } else {
                        skipped_notices.push(
                            "Skipped `browser` tool: set `OMS_BROWSER_CDP_URL` (e.g. `ws://127.0.0.1:9222/devtools/browser`) to attach a CDP browser."
                                .to_owned(),
                        );
                    }
                }
                #[cfg(not(feature = "tool-browser"))]
                {
                    skipped_notices.push(crate::modules::format_enable_hint(
                        "tool-browser",
                        Some("oms/tool-browser"),
                    ));
                }
            }
            "desktop" => {
                #[cfg(feature = "tool-desktop")]
                {
                    let supervisor = Arc::new(std::sync::Mutex::new(
                        oms_tool_desktop::DesktopSupervisor::new(
                            oms_tool_desktop::VirtualLinuxDesktopBackend::default(),
                        ),
                    ));
                    let observe_tool =
                        oms_tool_desktop::DesktopObserveTool::new(Arc::clone(&supervisor));
                    let desktop_tool = oms_tool_desktop::DesktopTool::from_supervisor(supervisor);
                    registry
                        .register_static(Arc::new(observe_tool) as Arc<dyn oms_sdk::Tool>)
                        .map_err(|error| {
                            format!("failed registering desktop_observe tool: {error}")
                        })?;
                    registry
                        .register_static(Arc::new(desktop_tool) as Arc<dyn oms_sdk::Tool>)
                        .map_err(|error| format!("failed registering desktop tool: {error}"))?;
                }
                #[cfg(not(feature = "tool-desktop"))]
                {
                    skipped_notices.push(crate::modules::format_enable_hint(
                        "tool-desktop",
                        Some("oms/tool-desktop"),
                    ));
                }
            }
            "mcp" => {
                #[cfg(feature = "tool-mcp-bridge")]
                {
                    let _mcp_registry = oms_tool_mcp_bridge::McpSessionRegistry::new();
                    skipped_notices.push(format!(
                        "MCP bridge `{}` (protocol {}) is compiled and ready; attach external MCP servers per session via confined store/MCP manifests.",
                        oms_tool_mcp_bridge::MODULE_ID,
                        oms_tool_mcp_bridge::MCP_PROTOCOL_VERSION,
                    ));
                }
                #[cfg(not(feature = "tool-mcp-bridge"))]
                {
                    skipped_notices
                        .push(crate::modules::format_enable_hint("tool-mcp-bridge", None));
                }
            }
            _ => {}
        }
    }

    // Load explicit dynamic confined store modules (supports both ConfinedNative RPC and
    // ConfinedComponent Wasm modules; works even with ZERO static tools compiled).
    let mut loaded_store_ids = BTreeSet::new();
    for module_id in explicit_store_modules {
        let trimmed = module_id.trim();
        if trimmed.is_empty() || !loaded_store_ids.insert(trimmed.to_owned()) {
            continue;
        }
        if let Err(err) = host
            .load_active_from_store_any(
                store_mgr,
                trimmed,
                context_scope,
                policy_epoch,
                auth_domain,
                Arc::clone(&fs_broker),
                WasmComponentConfig::default(),
                &mut registry,
            )
            .await
        {
            let shutdown_err = host.shutdown_all().await.err();
            let mut msg =
                format!("failed to load verified confined store module `{trimmed}`: {err}");
            if let Some(se) = shutdown_err {
                msg.push_str(" (cleanup error: ");
                msg.push_str(&se.to_string());
                msg.push(')');
            }
            return Err(msg);
        }
    }

    // Auto-load any authorized active modules installed in the local store for `context_scope`.
    let active_modules = match store_mgr.show_profile(context_scope) {
        Ok(profile) => profile.active_modules,
        Err(error) => {
            skipped_notices.push(format!(
                "Skipped every active store module: the installed profile cannot be read: {error}"
            ));
            Vec::new()
        }
    };
    for active in active_modules {
        let mid = active.identity.module_id.as_str().to_owned();
        if active.grant_check.is_authorized() && loaded_store_ids.insert(mid.clone()) {
            if let Err(err) = host
                .load_active_from_store_any(
                    store_mgr,
                    &mid,
                    context_scope,
                    policy_epoch,
                    auth_domain,
                    Arc::clone(&fs_broker),
                    WasmComponentConfig::default(),
                    &mut registry,
                )
                .await
            {
                skipped_notices.push(format!(
                    "Skipped auto-loading active store module `{mid}`: {err}"
                ));
            }
        }
    }

    let active_tool_ids: Vec<String> = registry
        .descriptors()
        .into_iter()
        .map(|descriptor| descriptor.tool_id)
        .collect();

    Ok(AssembledTools {
        registry,
        host,
        processes,
        active_tool_ids,
        skipped_notices,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use oms_security_runtime::LiveEpochFence;
    use oms_store::HostGrantStore;

    use super::*;

    #[tokio::test]
    async fn store_modules_are_not_left_out_without_a_notice() {
        let dir = std::env::temp_dir().join(format!("oms-next-profile-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let store = StoreManager::new(
            dir.clone(),
            HostGrantStore::open_for_data_dir(&dir).unwrap(),
        );
        let scope = ExecutionContextScope::UserGlobal;
        let notices = async || {
            assemble_tools(
                &ToolPackPreset::None,
                &dir,
                false,
                &dir,
                &store,
                &scope,
                PolicyEpoch::initial(),
                &AuthorizationDomain::new("test").unwrap(),
                Arc::new(ConfinedFsCapBroker::new(LiveEpochFence::initial())),
                &[],
                &OmsNextConfig::default(),
                false,
            )
            .await
            .unwrap()
            .skipped_notices
        };
        assert_eq!(notices().await, [] as [String; 0]);

        let pointer = store.active_pointer_path("oms/tool-files", &scope);
        fs::create_dir_all(pointer.parent().unwrap()).unwrap();
        fs::write(pointer, "not json").unwrap();
        let notices = notices().await;
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains("cannot be read"), "{notices:?}");
        drop(store);
        fs::remove_dir_all(&dir).unwrap();
    }
}
