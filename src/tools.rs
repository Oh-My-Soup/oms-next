//! Modular Slot 3 tool pack assembler & least-privilege `AuthorityLayers` builder
//! for lean-by-default `oms-next`.
//!
//! # Security Invariants
//! - `#![forbid(unsafe_code)]`
//! - Every static tool crate (`oms-tool-*`) is strictly `#[cfg(feature = "...")]`-gated.
//! - `$HOME` protection (`expose_workspace_root == false`) blocks registering workspace-scoped
//!   file/shell/LSP/DAP/disasm tools against `$HOME`.
//! - Dynamic OS-confined store modules (`host.load_active_from_store`) always work even in
//!   lean builds with zero static tools compiled in.

#![forbid(unsafe_code)]

use std::{collections::BTreeSet, path::Path, sync::Arc};

use oms_contracts::{AuthorizationDomain, ExecutionContextScope, PolicyEpoch, ResourceHandleId};
use oms_kernel::{AuthorityLayers, CapFlags, CapabilitySet, ResourceScope};
use oms_runtime::{
    ToolHost, ToolRegistry, WasmComponentConfig, canonical_resource_id,
    readonly_workspace_authority_layers,
};
use oms_security_runtime::ConfinedFsCapBroker;
use oms_store::StoreManager;
use serde::Serialize;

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

/// Names of the tools that the packs below can register.
pub(crate) const BUILT_IN_TOOL_IDS: [&str; 13] = [
    "beads",
    "board",
    "browser",
    "debug",
    "desktop",
    "desktop_observe",
    "disasm",
    "edit",
    "list_dir",
    "lsp",
    "read_file",
    "shell",
    "ssh",
];

/// Goes into the module digest of the tools that are compiled in.
const BUILD_IDENTITY: &str = concat!("oms-next ", env!("CARGO_PKG_VERSION"));

/// Metadata describing an opt-in static (and dynamically loadable) tool pack.
#[derive(Debug, Clone, Serialize)]
pub struct ToolPackInfo {
    pub short_name: &'static str,
    pub feature: &'static str,
    /// Module ID in a signed store, or `None` when the tool's repo builds no store artifact.
    pub store_module_id: Option<&'static str>,
    pub compiled: bool,
    pub description: &'static str,
}

/// Complete catalog of all 11 opt-in tool packs with compile-time presence flags.
pub fn all_tool_infos() -> Vec<ToolPackInfo> {
    vec![
        ToolPackInfo {
            short_name: "files",
            feature: "tool-files",
            store_module_id: Some("oms/tool-files"),
            compiled: cfg!(feature = "tool-files"),
            description: "Workspace file read/list mediated via ConfinedFsCapBroker",
        },
        ToolPackInfo {
            short_name: "edit",
            feature: "tool-edit",
            store_module_id: Some("oms/tool-edit"),
            compiled: cfg!(feature = "tool-edit"),
            description: "Hashline anchored code editing tool (PUT/CUT/REM/MV, 4-hex XXH32 tags)",
        },
        ToolPackInfo {
            short_name: "shell",
            feature: "tool-shell",
            store_module_id: Some("oms/tool-shell"),
            compiled: cfg!(feature = "tool-shell"),
            description: "Approval-gated workspace POSIX shell execution",
        },
        ToolPackInfo {
            short_name: "board",
            feature: "tool-board",
            store_module_id: Some("oms/tool-board"),
            compiled: cfg!(feature = "tool-board"),
            description: "Verus-verified Beads task DAG & governed multi-agent blackboard",
        },
        ToolPackInfo {
            short_name: "mcp",
            feature: "tool-mcp-bridge",
            store_module_id: None,
            compiled: cfg!(feature = "tool-mcp-bridge"),
            description: "Confined Model Context Protocol (MCP) server bridge",
        },
        ToolPackInfo {
            short_name: "lsp",
            feature: "tool-lsp",
            store_module_id: Some("oms/tool-lsp"),
            compiled: cfg!(feature = "tool-lsp"),
            description: "Language Server Protocol (LSP) workspace code intelligence",
        },
        ToolPackInfo {
            short_name: "dap",
            feature: "tool-dap",
            store_module_id: Some("oms/tool-dap"),
            compiled: cfg!(feature = "tool-dap"),
            description: "Debug Adapter Protocol (DAP) step debugging",
        },
        ToolPackInfo {
            short_name: "re-disasm",
            feature: "tool-re-disasm",
            store_module_id: Some("oms/tool-re-disasm"),
            compiled: cfg!(feature = "tool-re-disasm"),
            description: "Binary disassembly & reverse-engineering SQL analysis tool",
        },
        ToolPackInfo {
            short_name: "ssh",
            feature: "tool-ssh",
            store_module_id: Some("oms/tool-ssh"),
            compiled: cfg!(feature = "tool-ssh"),
            description: "Hardened SSH remote execution with brokered identity handles",
        },
        ToolPackInfo {
            short_name: "browser",
            feature: "tool-browser",
            store_module_id: Some("oms/tool-browser"),
            compiled: cfg!(feature = "tool-browser"),
            description: "Origin-gated headless CDP browser automation",
        },
        ToolPackInfo {
            short_name: "desktop",
            feature: "tool-desktop",
            store_module_id: Some("oms/tool-desktop"),
            compiled: cfg!(feature = "tool-desktop"),
            description: "Coordinate-safe desktop observation & gated computer use",
        },
    ]
}

/// Assembled static + dynamic confined tool registry and supervisor host.
pub struct AssembledTools {
    pub registry: ToolRegistry,
    pub host: ToolHost,
    /// Must be ended together with the session.
    pub processes: ToolProcesses,
    pub active_tool_ids: Vec<String>,
    pub skipped_notices: Vec<String>,
}

fn normalize_tool_pack_name(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "files" | "tool-files" | "oms/tool-files" => Some("files"),
        "edit" | "hashline" | "hashline-edit" | "tool-edit" | "oms/tool-edit" => Some("edit"),
        "shell" | "tool-shell" | "oms/tool-shell" => Some("shell"),
        "board" | "beads" | "tool-board" | "oms/tool-board" => Some("board"),
        "mcp" | "mcp-bridge" | "tool-mcp-bridge" | "oms/tool-mcp-bridge" => Some("mcp"),
        "lsp" | "tool-lsp" | "oms/tool-lsp" => Some("lsp"),
        "dap" | "debug" | "tool-dap" | "oms/tool-dap" => Some("dap"),
        "re-disasm" | "disasm" | "tool-re-disasm" | "oms/tool-re-disasm" => Some("re-disasm"),
        "ssh" | "tool-ssh" | "oms/tool-ssh" => Some("ssh"),
        "browser" | "tool-browser" | "oms/tool-browser" => Some("browser"),
        "desktop" | "tool-desktop" | "oms/tool-desktop" => Some("desktop"),
        _ => None,
    }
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
    if let Ok(profile) = store_mgr.show_profile(context_scope) {
        for active in profile.active_modules {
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

/// Build Verus-verified 6-layer [`AuthorityLayers`] matching `preset` and workspace exposure,
/// while preserving `ApprovalPolicyConfig` interactive approval gating for mutating/exec tools.
pub fn build_authority_layers(
    ws_handle: &ResourceHandleId,
    preset: &ToolPackPreset,
    expose_workspace_root: bool,
) -> AuthorityLayers {
    match preset {
        ToolPackPreset::Safe | ToolPackPreset::None => {
            readonly_workspace_authority_layers(ws_handle)
        }
        ToolPackPreset::Standard => {
            if !expose_workspace_root {
                return readonly_workspace_authority_layers(ws_handle);
            }
            let mut flags = CapFlags::empty();
            flags.fs_read = true;
            flags.fs_write = true;
            flags.process_spawn = true;
            // For shell calls that ask for the network. The user approves each one.
            flags.network_connect = true;
            flags.session_read = true;
            flags.session_append = true;
            flags.artifact_read = true;
            let cap = CapabilitySet {
                flags,
                resource_scope: ResourceScope::Any,
                secret_scope: ResourceScope::Empty,
            };
            AuthorityLayers {
                admin: CapabilitySet::unbounded(),
                user: cap,
                module: cap,
                session: cap,
                parent: CapabilitySet::unbounded(),
                invocation: CapabilitySet::unbounded(),
            }
        }
        ToolPackPreset::Full => {
            let mut flags = CapFlags::all();
            if !expose_workspace_root {
                flags.fs_read = false;
                flags.fs_write = false;
            }
            let cap = CapabilitySet {
                flags,
                resource_scope: ResourceScope::Any,
                secret_scope: ResourceScope::Any,
            };
            AuthorityLayers {
                admin: CapabilitySet::unbounded(),
                user: cap,
                module: cap,
                session: cap,
                parent: CapabilitySet::unbounded(),
                invocation: CapabilitySet::unbounded(),
            }
        }
        ToolPackPreset::Custom(items) => {
            let mut flags = CapFlags::empty();
            let mut needs_any_resource = false;
            let mut needs_secret_scope = false;
            let mut only_files = !items.is_empty();
            let mut only_workspace_fs = !items.is_empty();

            for raw in items {
                match normalize_tool_pack_name(raw) {
                    Some("files") => {
                        if expose_workspace_root {
                            flags.fs_read = true;
                        }
                    }
                    Some("edit") => {
                        only_files = false;
                        if expose_workspace_root {
                            flags.fs_read = true;
                            flags.fs_write = true;
                        }
                    }
                    Some("board") => {
                        only_files = false;
                        only_workspace_fs = false;
                        flags.fs_read = true;
                        flags.fs_write = true;
                        flags.session_read = true;
                        flags.session_append = true;
                        needs_any_resource = true;
                    }
                    Some("shell") => {
                        only_files = false;
                        only_workspace_fs = false;
                        if expose_workspace_root {
                            flags.fs_read = true;
                            flags.fs_write = true;
                            flags.process_spawn = true;
                            flags.network_connect = true;
                            needs_any_resource = true;
                        }
                    }
                    Some(pack @ ("lsp" | "dap")) => {
                        only_files = false;
                        only_workspace_fs = false;
                        if expose_workspace_root {
                            flags.fs_read = true;
                            flags.process_spawn = true;
                            // A language server gets part of the rights of the call that starts it.
                            flags.delegate |= pack == "lsp";
                            // For servers and adapters that the user configured without a sandbox.
                            flags.fs_write = true;
                            flags.network_connect = true;
                            needs_any_resource = true;
                        }
                    }
                    Some("re-disasm") => {
                        only_files = false;
                        only_workspace_fs = false;
                        if expose_workspace_root {
                            flags.fs_read = true;
                            flags.fs_write = true;
                            flags.process_spawn = true;
                            flags.artifact_read = true;
                            needs_any_resource = true;
                        }
                    }
                    Some("ssh") => {
                        only_files = false;
                        only_workspace_fs = false;
                        flags.process_spawn = true;
                        flags.network_connect = true;
                        flags.secret_use = true;
                        needs_any_resource = true;
                        needs_secret_scope = true;
                    }
                    Some("browser" | "mcp") => {
                        only_files = false;
                        only_workspace_fs = false;
                        flags.process_spawn = true;
                        flags.network_connect = true;
                        needs_any_resource = true;
                    }
                    Some("desktop") => {
                        only_files = false;
                        only_workspace_fs = false;
                        flags.process_spawn = true;
                        flags.artifact_read = true;
                        needs_any_resource = true;
                    }
                    _ => {
                        only_files = false;
                        only_workspace_fs = false;
                    }
                }
            }

            if only_files {
                return readonly_workspace_authority_layers(ws_handle);
            }

            let cap = CapabilitySet {
                flags,
                resource_scope: if needs_any_resource {
                    ResourceScope::Any
                } else if only_workspace_fs && expose_workspace_root {
                    ResourceScope::Single(canonical_resource_id(ws_handle.as_str(), ""))
                } else {
                    ResourceScope::Empty
                },
                secret_scope: if needs_secret_scope {
                    ResourceScope::Any
                } else {
                    ResourceScope::Empty
                },
            };
            AuthorityLayers {
                admin: CapabilitySet::unbounded(),
                user: cap,
                module: cap,
                session: cap,
                parent: CapabilitySet::unbounded(),
                invocation: CapabilitySet::unbounded(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_tool_infos_lists_eleven_packs() {
        let infos = all_tool_infos();
        assert_eq!(infos.len(), 11);
        assert!(infos.iter().any(|info| info.short_name == "files"));
        assert!(infos.iter().any(|info| info.short_name == "edit"));
        assert!(infos.iter().any(|info| info.short_name == "board"));
        assert!(infos.iter().any(|info| info.short_name == "desktop"));
    }

    #[test]
    fn custom_files_and_edit_scopes_strictly_to_workspace_without_exec() {
        let ws = ResourceHandleId::new("workspace").unwrap();
        let custom = build_authority_layers(
            &ws,
            &ToolPackPreset::Custom(vec!["files".to_owned(), "edit".to_owned()]),
            true,
        );
        let eff = custom.effective();
        assert!(eff.flags.fs_read);
        assert!(eff.flags.fs_write);
        assert!(!eff.flags.process_spawn);
        assert!(!eff.flags.network_connect);
        assert_eq!(
            eff.resource_scope,
            ResourceScope::Single(canonical_resource_id("workspace", ""))
        );
    }

    #[test]
    fn compiled_tools_have_a_known_name() {
        let compiled: &[&str] = &[
            #[cfg(feature = "tool-board")]
            oms_tool_board::BEADS_TOOL_ID,
            #[cfg(feature = "tool-board")]
            oms_tool_board::BOARD_TOOL_ID,
            #[cfg(feature = "tool-browser")]
            oms_tool_browser::BROWSER_TOOL_ID,
            #[cfg(feature = "tool-dap")]
            oms_tool_dap::DAP_TOOL_ID,
            #[cfg(feature = "tool-desktop")]
            oms_tool_desktop::DESKTOP_OBSERVE_TOOL_ID,
            #[cfg(feature = "tool-desktop")]
            oms_tool_desktop::DESKTOP_TOOL_ID,
            #[cfg(feature = "tool-edit")]
            oms_tool_edit::EDIT_TOOL_ID,
            #[cfg(feature = "tool-lsp")]
            oms_tool_lsp::LSP_TOOL_ID,
            #[cfg(feature = "tool-re-disasm")]
            oms_tool_re_disasm::DISASM_TOOL_ID,
            #[cfg(feature = "tool-shell")]
            oms_tool_shell::SHELL_TOOL_ID,
        ];
        for name in compiled {
            assert!(BUILT_IN_TOOL_IDS.contains(name), "{name}");
        }
    }

    #[test]
    fn tool_and_module_catalogs_agree_on_store_ids() {
        let modules = crate::modules::all_module_entries();
        for info in all_tool_infos() {
            let module = modules
                .iter()
                .find(|entry| entry.feature == info.feature)
                .unwrap();
            assert_eq!(info.store_module_id, module.store_module_id);
        }
    }

    #[test]
    fn authority_layers_enforces_least_privilege_for_safe_and_standard() {
        let ws = ResourceHandleId::new("workspace").unwrap();
        let safe = build_authority_layers(&ws, &ToolPackPreset::Safe, true);
        let safe_eff = safe.effective();
        assert!(safe_eff.flags.fs_read);
        assert!(!safe_eff.flags.fs_write);
        assert!(!safe_eff.flags.process_spawn);
        assert!(!safe_eff.flags.network_connect);

        let std_home = build_authority_layers(&ws, &ToolPackPreset::Standard, false);
        assert!(!std_home.effective().flags.process_spawn);
        assert!(!std_home.effective().flags.fs_write);

        let std_proj = build_authority_layers(&ws, &ToolPackPreset::Standard, true);
        let proj_eff = std_proj.effective();
        assert!(proj_eff.flags.fs_read);
        assert!(proj_eff.flags.fs_write);
        assert!(proj_eff.flags.process_spawn);
        assert!(!proj_eff.flags.secret_use);

        // A shell call that asks for the network must reach the approval prompt.
        for preset in [
            ToolPackPreset::Standard,
            ToolPackPreset::Custom(vec!["shell".to_owned()]),
        ] {
            let layers = build_authority_layers(&ws, &preset, true);
            assert!(layers.effective().flags.network_connect, "{preset:?}");
        }
        let disasm = ToolPackPreset::Custom(vec!["re-disasm".to_owned()]);
        let layers = build_authority_layers(&ws, &disasm, true);
        assert!(!layers.effective().flags.network_connect);
    }

    /// What a call of the only enabled tool asks for must be admitted, or nobody can approve it.
    #[test]
    fn a_tool_enabled_on_its_own_may_ask_for_what_its_calls_need() {
        let ws = ResourceHandleId::new("workspace").unwrap();
        for (pack, needs_delegate) in [("lsp", true), ("dap", false)] {
            let preset = ToolPackPreset::Custom(vec![pack.to_owned()]);
            let flags = build_authority_layers(&ws, &preset, true).effective().flags;
            assert!(flags.fs_read && flags.process_spawn, "{pack}");
            assert!(flags.fs_write && flags.network_connect, "{pack}");
            assert_eq!(flags.delegate, needs_delegate, "{pack}");
        }
    }
}
