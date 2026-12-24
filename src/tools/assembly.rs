//! Registers the tools of a session: the packs that are compiled in, and modules from a store.

use std::{collections::BTreeSet, path::Path, sync::Arc};

#[cfg(any(
    feature = "mesh",
    feature = "tool-board",
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-desktop",
    feature = "tool-edit",
    feature = "tool-files",
    feature = "tool-lsp",
    feature = "tool-re-disasm",
    feature = "tool-shell",
    feature = "tool-ssh",
    feature = "tool-web"
))]
use async_trait::async_trait;
use oms_contracts::{AuthorizationDomain, ExecutionContextScope, PolicyEpoch};
#[cfg(any(
    feature = "mesh",
    feature = "tool-board",
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-desktop",
    feature = "tool-edit",
    feature = "tool-files",
    feature = "tool-lsp",
    feature = "tool-re-disasm",
    feature = "tool-shell",
    feature = "tool-ssh",
    feature = "tool-web"
))]
use oms_contracts::{
    CapabilitySpec, ConflictFootprint, ResourceHandleId, ToolDescriptor, ToolInvocation, ToolOutput,
};
use oms_runtime::{ToolHost, ToolRegistry, WasmComponentConfig};
use oms_sdk::Tool;
#[cfg(any(
    feature = "mesh",
    feature = "tool-board",
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-desktop",
    feature = "tool-edit",
    feature = "tool-files",
    feature = "tool-lsp",
    feature = "tool-re-disasm",
    feature = "tool-shell",
    feature = "tool-ssh",
    feature = "tool-web"
))]
use oms_sdk::{SdkError, ToolExecutionContext};
use oms_security_runtime::{ConfinedFsCapBroker, LiveEpochFence, StreamingLiteralRedactor};
use oms_store::StoreManager;
#[cfg(any(
    feature = "mesh",
    feature = "tool-board",
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-desktop",
    feature = "tool-edit",
    feature = "tool-files",
    feature = "tool-lsp",
    feature = "tool-re-disasm",
    feature = "tool-shell",
    feature = "tool-ssh",
    feature = "tool-web"
))]
use oms_store::with_workspace_handle;
#[cfg(any(
    feature = "mesh",
    feature = "tool-board",
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-desktop",
    feature = "tool-edit",
    feature = "tool-files",
    feature = "tool-lsp",
    feature = "tool-re-disasm",
    feature = "tool-shell",
    feature = "tool-ssh",
    feature = "tool-web"
))]
use serde_json::Value;

#[cfg(feature = "tool-board")]
use super::board_database;
#[cfg(feature = "tool-web")]
use super::web;
use super::{all_tool_infos, normalize_tool_pack_name};
#[cfg(any(
    feature = "mesh",
    feature = "tool-board",
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-desktop",
    feature = "tool-edit",
    feature = "tool-files",
    feature = "tool-lsp",
    feature = "tool-re-disasm",
    feature = "tool-shell",
    feature = "tool-ssh",
    feature = "tool-web"
))]
use crate::runtime_stack::workspace_handle;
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
    modules::format_enable_hint,
    tool_processes::ToolProcesses,
};

/// Goes into the module digest of the tools that are compiled in.
const BUILD_IDENTITY: &str = concat!("oms-next ", env!("CARGO_PKG_VERSION"));

/// Assembled static + dynamic confined tool registry and supervisor host.
pub(crate) struct AssembledTools {
    pub registry: ToolRegistry,
    pub host: ToolHost,
    /// Must be ended together with the session.
    pub processes: ToolProcesses,
    pub active_tool_ids: Vec<String>,
    pub skipped_notices: Vec<String>,
}

/// Whether a session with this selection gets the tools of `pack`, if they are compiled in.
#[cfg(any(feature = "mesh", feature = "tool-board"))]
pub(crate) fn has_tool_pack(preset: &ToolPackPreset, pack: &str) -> bool {
    requested_tool_packs(preset, &mut Vec::new()).contains(&pack)
}

fn requested_tool_packs(
    preset: &ToolPackPreset,
    skipped_notices: &mut Vec<String>,
) -> Vec<&'static str> {
    match preset {
        ToolPackPreset::None => Vec::new(),
        ToolPackPreset::Safe => with_swarm(vec!["files", "board"]),
        ToolPackPreset::Standard => with_swarm(vec!["files", "edit", "board", "shell"]),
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
            "web",
            "mcp",
            "mesh",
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

/// Agents can work together wherever that is possible. Without the module, only those are told how
/// to get it who ask for everything.
fn with_swarm(mut packs: Vec<&'static str>) -> Vec<&'static str> {
    if cfg!(feature = "mesh") {
        packs.push("mesh");
    }
    packs
}

/// Why `pack` is left out when the workspace is the home directory, or `None` if it does not work on
/// the files of the workspace.
fn home_directory_notice(pack: &str) -> Option<&'static str> {
    match pack {
        "files" => Some(
            "Skipped `files` (`read_file`, `list_dir`): launched from `$HOME`, which is protected from exposure as an unrestricted workspace root; launch inside a project directory to enable workspace file tools.",
        ),
        "edit" => Some(
            "Skipped `edit` (hashline): launched from `$HOME`, which is protected from workspace file writes; launch inside a project directory to enable `edit`.",
        ),
        "shell" => Some(
            "Skipped `shell`: launched from `$HOME`, which is protected from workspace shell execution; launch inside a project directory to enable `shell`.",
        ),
        "lsp" => Some("Skipped `lsp`: disabled while launched from `$HOME`."),
        "dap" => Some("Skipped `dap`: disabled while launched from `$HOME`."),
        "re-disasm" => Some("Skipped `re-disasm`: disabled while launched from `$HOME`."),
        _ => None,
    }
}

/// Changes a tool before a session gets it.
type Adapt<'a> = &'a (dyn Fn(Arc<dyn Tool>) -> Arc<dyn Tool> + Sync);

/// Binds static tool capabilities that declare the published `workspace-root` placeholder handle
/// to the host's registered workspace handle (`workspace`), matching what `oms-store` does when
/// loading store modules and keeping `root_handle` validation strict (no untrusted argument
/// rewriting).
#[cfg(any(
    feature = "mesh",
    feature = "tool-board",
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-desktop",
    feature = "tool-edit",
    feature = "tool-files",
    feature = "tool-lsp",
    feature = "tool-re-disasm",
    feature = "tool-shell",
    feature = "tool-ssh",
    feature = "tool-web"
))]
struct WorkspaceHandleTool {
    inner: Arc<dyn Tool>,
    host_handle: ResourceHandleId,
}

#[cfg(any(
    feature = "mesh",
    feature = "tool-board",
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-desktop",
    feature = "tool-edit",
    feature = "tool-files",
    feature = "tool-lsp",
    feature = "tool-re-disasm",
    feature = "tool-shell",
    feature = "tool-ssh",
    feature = "tool-web"
))]
impl WorkspaceHandleTool {
    fn rewrite_footprint(&self, mut footprint: ConflictFootprint) -> ConflictFootprint {
        for resource in footprint
            .read_resources
            .iter_mut()
            .chain(footprint.write_resources.iter_mut())
        {
            if resource.as_str() == "workspace-root" {
                resource.clone_from(&self.host_handle);
            }
        }
        footprint
    }
}

#[cfg(any(
    feature = "mesh",
    feature = "tool-board",
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-desktop",
    feature = "tool-edit",
    feature = "tool-files",
    feature = "tool-lsp",
    feature = "tool-re-disasm",
    feature = "tool-shell",
    feature = "tool-ssh",
    feature = "tool-web"
))]
#[async_trait]
impl Tool for WorkspaceHandleTool {
    fn descriptor(&self) -> ToolDescriptor {
        let mut descriptor = self.inner.descriptor();
        descriptor.required_capabilities =
            with_workspace_handle(&descriptor.required_capabilities, &self.host_handle);
        descriptor.conflict_footprint = descriptor
            .conflict_footprint
            .map(|footprint| self.rewrite_footprint(footprint));
        descriptor
    }

    fn invocation_capabilities(&self, arguments: &Value) -> Result<Vec<CapabilitySpec>, SdkError> {
        let capabilities = self.inner.invocation_capabilities(arguments)?;
        Ok(with_workspace_handle(&capabilities, &self.host_handle))
    }

    fn invocation_footprint(&self, arguments: &Value) -> Option<ConflictFootprint> {
        self.inner
            .invocation_footprint(arguments)
            .map(|footprint| self.rewrite_footprint(footprint))
    }

    async fn execute(
        &self,
        invocation: ToolInvocation,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, SdkError> {
        self.inner.execute(invocation, ctx).await
    }
}

#[cfg(any(
    feature = "mesh",
    feature = "tool-board",
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-desktop",
    feature = "tool-edit",
    feature = "tool-files",
    feature = "tool-lsp",
    feature = "tool-re-disasm",
    feature = "tool-shell",
    feature = "tool-ssh",
    feature = "tool-web"
))]
fn register(
    registry: &mut ToolRegistry,
    adapt: Adapt<'_>,
    name: &str,
    tool: Arc<dyn Tool>,
) -> OmsResult<()> {
    let host_handle = workspace_handle()?;
    let bound: Arc<dyn Tool> = Arc::new(WorkspaceHandleTool {
        inner: tool,
        host_handle,
    });
    registry
        .register_static(adapt(bound))
        .map_err(|error| format!("failed registering {name} tool: {error}"))
}

/// Assemble compiled static tools matching `preset` plus any explicit and authorized active
/// OS-confined modules installed in `store_mgr`.
///
/// `swarm_tools` are the tools of the pack `mesh`, which know more about the session than this
/// module does. `automatic_approval` says that nobody is asked before a call runs. `adapt` changes
/// every tool that is compiled in.
#[expect(
    clippy::too_many_arguments,
    reason = "the only caller has each of these values on its own, and passes each once"
)]
#[cfg_attr(
    not(all(
        feature = "tool-board",
        feature = "tool-web",
        any(
            feature = "tool-browser",
            feature = "tool-dap",
            feature = "tool-lsp",
            feature = "tool-mcp-bridge",
            feature = "tool-shell",
            feature = "tool-ssh"
        )
    )),
    expect(
        unused_variables,
        reason = "only specific tool packs use data_dir, epochs, redactor, or config"
    )
)]
pub(crate) async fn assemble_tools(
    preset: &ToolPackPreset,
    workspace: &Path,
    expose_workspace_root: bool,
    data_dir: &Path,
    store_mgr: &StoreManager,
    context_scope: &ExecutionContextScope,
    policy_epoch: PolicyEpoch,
    auth_domain: &AuthorizationDomain,
    fs_broker: Arc<ConfinedFsCapBroker>,
    epochs: &LiveEpochFence,
    redactor: &StreamingLiteralRedactor,
    explicit_store_modules: &[String],
    allow_store_modules: bool,
    #[cfg(feature = "mesh")] swarm_tools: &[Arc<dyn Tool>],
    cfg: &OmsNextConfig,
    automatic_approval: bool,
    adapt: Adapt<'_>,
) -> OmsResult<AssembledTools> {
    let mut registry = ToolRegistry::new();
    registry.watch_grants(store_mgr.grant_store().clone());
    registry.set_build_identity(BUILD_IDENTITY);
    let mut host = ToolHost::new();
    #[cfg_attr(
        not(any(feature = "tool-dap", feature = "tool-lsp")),
        expect(unused_mut, reason = "only these tools keep processes running")
    )]
    let mut processes = ToolProcesses::default();
    let mut skipped_notices = Vec::new();

    let requested = requested_tool_packs(preset, &mut skipped_notices);
    #[cfg(all(feature = "tool-edit", feature = "tool-files"))]
    let edit_requested = requested.contains(&"edit");
    #[cfg(feature = "tool-edit")]
    let edit_store = oms_tool_edit::EditStore::new();

    let catalog = all_tool_infos();
    for pack in requested {
        if let Some(missing) = catalog
            .iter()
            .find(|info| info.short_name == pack && !info.compiled)
        {
            skipped_notices.push(format_enable_hint(missing.feature, missing.store_module_id));
            continue;
        }
        if !expose_workspace_root {
            if let Some(notice) = home_directory_notice(pack) {
                skipped_notices.push(notice.to_owned());
                continue;
            }
        }
        match pack {
            #[cfg(feature = "tool-files")]
            "files" => {
                #[cfg(feature = "tool-edit")]
                let read_tool: Arc<dyn Tool> = if edit_requested {
                    // An edit must name lines that the model has read.
                    let reads = edit_store.clone();
                    Arc::new(
                        oms_tool_files::ObservableReadFileTool::new()
                            .with_default_hashline(true)
                            .with_observer(Arc::new(move |path, lf_text, displayed| {
                                reads.record_read(path, lf_text, displayed);
                            })),
                    )
                } else {
                    Arc::new(oms_tool_files::ReadFileTool)
                };
                #[cfg(not(feature = "tool-edit"))]
                let read_tool: Arc<dyn Tool> = Arc::new(oms_tool_files::ReadFileTool);
                register(&mut registry, adapt, "read_file", read_tool)?;
                let list_tool = Arc::new(oms_tool_files::ListDirTool);
                register(&mut registry, adapt, "list_dir", list_tool)?;
            }
            #[cfg(feature = "tool-edit")]
            "edit" => {
                let edit_tool = oms_tool_edit::HashlineEditTool::with_store(edit_store.clone());
                register(&mut registry, adapt, "edit", Arc::new(edit_tool))?;
            }
            #[cfg(feature = "tool-board")]
            "board" => {
                let beads_tool = oms_tool_board::BeadsToolExecutor::new(workspace);
                register(&mut registry, adapt, "beads", Arc::new(beads_tool))?;

                let board_path = board_database(data_dir);
                let mut board_cfg = oms_tool_board::BoardStoreConfig::new(board_path.clone());
                if expose_workspace_root {
                    board_cfg = board_cfg.with_workspace_root(workspace);
                }
                let board_store = oms_tool_board::BoardStore::open(board_cfg).map_err(|error| {
                    format!(
                        "failed opening board store `{}`: {error}",
                        board_path.display()
                    )
                })?;
                let board_tool = oms_tool_board::BoardToolExecutor::new(board_store);
                register(&mut registry, adapt, "board", Arc::new(board_tool))?;
            }
            #[cfg(feature = "tool-shell")]
            "shell" => {
                let config = tool_config::shell_config(cfg, workspace, automatic_approval);
                // The tool stays, so that a call tells the model the reason too.
                if let Err(problem) = config.check_shell() {
                    skipped_notices.push(problem);
                } else if let Some(notice) = cfg.missing_shell_sandbox_notice() {
                    skipped_notices.push(notice.to_owned());
                }
                let shell_tool = oms_tool_shell::ShellTool::new(config);
                register(&mut registry, adapt, "shell", Arc::new(shell_tool))?;
            }
            #[cfg(feature = "tool-lsp")]
            "lsp" => {
                let lsp_tool = Arc::new(oms_tool_lsp::LspTool::new(tool_config::lsp_config(
                    cfg,
                    workspace,
                    automatic_approval,
                    &mut skipped_notices,
                )));
                processes.watch_language_servers(Arc::clone(&lsp_tool));
                register(&mut registry, adapt, "lsp", lsp_tool)?;
            }
            #[cfg(feature = "tool-dap")]
            "dap" => {
                let dap_tool = Arc::new(oms_tool_dap::DapTool::new(tool_config::dap_config(
                    cfg,
                    workspace,
                    automatic_approval,
                    &mut skipped_notices,
                )));
                processes.watch_debug_adapters(Arc::clone(&dap_tool));
                register(&mut registry, adapt, "dap", dap_tool)?;
            }
            #[cfg(feature = "tool-re-disasm")]
            "re-disasm" => {
                let config = oms_tool_re_disasm::DisasmToolConfig::new(workspace);
                let disasm_tool = oms_tool_re_disasm::DisasmTool::new(config);
                register(&mut registry, adapt, "disasm", Arc::new(disasm_tool))?;
            }
            #[cfg(feature = "tool-ssh")]
            "ssh" => {
                let ssh_tool = oms_tool_ssh::SshTool::new(tool_config::ssh_config(
                    cfg,
                    workspace,
                    automatic_approval,
                    &mut skipped_notices,
                ));
                register(&mut registry, adapt, "ssh", Arc::new(ssh_tool))?;
            }
            #[cfg(feature = "tool-browser")]
            "browser" => {
                let cdp_url = std::env::var("OMS_BROWSER_CDP_URL")
                    .ok()
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty());
                if let Some(url) = cdp_url {
                    let browser_tool = tool_config::browser_tool(
                        cfg,
                        url,
                        automatic_approval,
                        &mut skipped_notices,
                    );
                    register(&mut registry, adapt, "browser", Arc::new(browser_tool))?;
                } else {
                    skipped_notices.push(
                        "Skipped `browser` tool: set `OMS_BROWSER_CDP_URL` (e.g. `ws://127.0.0.1:9222/devtools/browser`) to attach a CDP browser."
                            .to_owned(),
                    );
                }
            }
            #[cfg(feature = "tool-desktop")]
            "desktop" => {
                let supervisor = Arc::new(std::sync::Mutex::new(
                    oms_tool_desktop::DesktopSupervisor::new(
                        oms_tool_desktop::VirtualLinuxDesktopBackend::default(),
                    ),
                ));
                let observe_tool =
                    oms_tool_desktop::DesktopObserveTool::new(Arc::clone(&supervisor));
                let desktop_tool = oms_tool_desktop::DesktopTool::from_supervisor(supervisor);
                register(
                    &mut registry,
                    adapt,
                    "desktop_observe",
                    Arc::new(observe_tool),
                )?;
                register(&mut registry, adapt, "desktop", Arc::new(desktop_tool))?;
            }
            #[cfg(feature = "tool-web")]
            "web" => {
                let (fetch_tool, search_tool) = web::build_web_tools(epochs.clone(), redactor)?;
                register(&mut registry, adapt, "fetch", fetch_tool)?;
                register(&mut registry, adapt, "web_search", search_tool)?;
            }
            #[cfg(feature = "tool-mcp-bridge")]
            "mcp" => {
                let mut opts = oms_tool_mcp_bridge::McpDiscoveryOptions::new()
                    .with_project_config(cfg.mcp.enable_project_config);
                if !cfg.mcp.only_mcp.is_empty() {
                    opts = opts.with_only_mcp(cfg.mcp.only_mcp.iter().cloned());
                }
                let user_cfg_dir = oms_platform_user::config_home().map(|dir| dir.join("oms-next"));
                let discovered = oms_tool_mcp_bridge::discover_mcp_configs_with_options(
                    user_cfg_dir.as_deref(),
                    expose_workspace_root.then_some(workspace),
                    &opts,
                );
                match discovered {
                    Ok(found) => {
                        if !found.skipped_project_configs.is_empty() {
                            skipped_notices.push(format!(
                                "Skipped {} project MCP config file(s) (`mcp.enable_project_config = false`; R13).",
                                found.skipped_project_configs.len()
                            ));
                        }
                        skipped_notices.push(format!(
                            "MCP bridge `{}` (protocol {}, {} server(s) discovered; project_config={}) is ready.",
                            oms_tool_mcp_bridge::MODULE_ID,
                            oms_tool_mcp_bridge::MCP_PROTOCOL_VERSION,
                            found.len(),
                            cfg.mcp.enable_project_config,
                        ));
                    }
                    Err(error) => skipped_notices.push(format!(
                        "MCP bridge `{}` config discovery skipped: {error}",
                        oms_tool_mcp_bridge::MODULE_ID
                    )),
                }
            }
            #[cfg(feature = "mesh")]
            "mesh" => {
                for tool in swarm_tools {
                    let name = tool.descriptor().tool_id;
                    register(&mut registry, adapt, &name, Arc::clone(tool))?;
                }
            }
            _ => {}
        }
    }

    if allow_store_modules {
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

    use oms_security_runtime::{DEFAULT_MAX_PATTERN_BYTES, LiveEpochFence};
    use oms_store::HostGrantStore;

    use super::*;

    fn test_redactor() -> StreamingLiteralRedactor {
        StreamingLiteralRedactor::new(Vec::new(), DEFAULT_MAX_PATTERN_BYTES).unwrap()
    }

    #[cfg(feature = "mesh")]
    struct Named(&'static str);

    #[cfg(feature = "mesh")]
    #[async_trait]
    impl Tool for Named {
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                tool_id: self.0.to_owned(),
                description: String::new(),
                input_schema_json: serde_json::json!({"type": "object"}),
                scheduling_class: oms_contracts::SchedulingClass::Read,
                conflict_footprint: None,
                approval_severity: oms_contracts::ApprovalSeverity::Low,
                speculation_class: oms_contracts::SpeculationClass::None,
                mount_mode: oms_contracts::MountMode::TopLevel,
                required_capabilities: Vec::new(),
            }
        }

        async fn execute(
            &self,
            _: ToolInvocation,
            _: ToolExecutionContext,
        ) -> Result<ToolOutput, SdkError> {
            Ok(ToolOutput::text(""))
        }
    }

    /// A module that has a tool with the same name is then refused, as for every other pack.
    #[cfg(feature = "mesh")]
    #[tokio::test]
    async fn the_swarm_tools_are_there_before_the_store_modules() {
        let dir = std::env::temp_dir().join(format!("oms-next-order-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let store = StoreManager::new(
            dir.clone(),
            HostGrantStore::open_for_data_dir(&dir).unwrap(),
        );
        let swarm_tools: [Arc<dyn Tool>; 2] = [Arc::new(Named("swarm")), Arc::new(Named("mesh"))];
        let registered = std::sync::Mutex::new(Vec::new());
        let note = |tool: Arc<dyn Tool>| {
            registered.lock().unwrap().push(tool.descriptor().tool_id);
            tool
        };
        for (modules, is_complete) in [(vec![], true), (vec!["test/missing".to_owned()], false)] {
            registered.lock().unwrap().clear();
            let epochs = LiveEpochFence::initial();
            let redactor = test_redactor();
            let assembled = assemble_tools(
                &ToolPackPreset::parse("mesh"),
                &dir,
                false,
                &dir,
                &store,
                &ExecutionContextScope::UserGlobal,
                PolicyEpoch::initial(),
                &AuthorizationDomain::new("test").unwrap(),
                Arc::new(ConfinedFsCapBroker::new(epochs.clone())),
                &epochs,
                &redactor,
                &modules,
                true,
                &swarm_tools,
                &OmsNextConfig::default(),
                false,
                &note,
            )
            .await;
            // The missing module stops everything, so what is registered now came before it.
            assert_eq!(assembled.is_ok(), is_complete);
            assert_eq!(*registered.lock().unwrap(), ["swarm", "mesh"]);
            if let Ok(assembled) = assembled {
                assert_eq!(assembled.active_tool_ids, ["mesh", "swarm"]);
            }
        }
        drop(store);
        fs::remove_dir_all(&dir).unwrap();
    }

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
            let epochs = LiveEpochFence::initial();
            let redactor = test_redactor();
            assemble_tools(
                &ToolPackPreset::None,
                &dir,
                false,
                &dir,
                &store,
                &scope,
                PolicyEpoch::initial(),
                &AuthorizationDomain::new("test").unwrap(),
                Arc::new(ConfinedFsCapBroker::new(epochs.clone())),
                &epochs,
                &redactor,
                &[],
                true,
                #[cfg(feature = "mesh")]
                &[],
                &OmsNextConfig::default(),
                false,
                &std::convert::identity,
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

    #[tokio::test]
    async fn disabled_store_loading_skips_explicit_and_active_store_modules() {
        let dir =
            std::env::temp_dir().join(format!("oms-next-store-disabled-{}", std::process::id()));
        fs::remove_dir_all(&dir).ok();
        fs::create_dir_all(&dir).unwrap();
        let store = StoreManager::new(
            dir.clone(),
            HostGrantStore::open_for_data_dir(&dir).unwrap(),
        );
        let scope = ExecutionContextScope::UserGlobal;
        let pointer = store.active_pointer_path("oms/tool-files", &scope);
        fs::create_dir_all(pointer.parent().unwrap()).unwrap();
        fs::write(pointer, "not json").unwrap();

        let explicit = vec!["test/missing".to_owned()];
        let epochs = LiveEpochFence::initial();
        let redactor = test_redactor();
        // Positive control: when store loading is enabled, explicit missing module fails.
        assert!(
            assemble_tools(
                &ToolPackPreset::None,
                &dir,
                false,
                &dir,
                &store,
                &scope,
                PolicyEpoch::initial(),
                &AuthorizationDomain::new("test").unwrap(),
                Arc::new(ConfinedFsCapBroker::new(epochs.clone())),
                &epochs,
                &redactor,
                &explicit,
                true,
                #[cfg(feature = "mesh")]
                &[],
                &OmsNextConfig::default(),
                false,
                &std::convert::identity,
            )
            .await
            .is_err()
        );

        // When store loading is disabled (e.g. remote guest subagents), neither explicit nor
        // profile active modules are touched.
        let assembled = assemble_tools(
            &ToolPackPreset::None,
            &dir,
            false,
            &dir,
            &store,
            &scope,
            PolicyEpoch::initial(),
            &AuthorizationDomain::new("test").unwrap(),
            Arc::new(ConfinedFsCapBroker::new(epochs.clone())),
            &epochs,
            &redactor,
            &explicit,
            false,
            #[cfg(feature = "mesh")]
            &[],
            &OmsNextConfig::default(),
            false,
            &std::convert::identity,
        )
        .await
        .unwrap();
        assert_eq!(assembled.active_tool_ids, [] as [String; 0]);
        assert_eq!(assembled.skipped_notices, [] as [String; 0]);

        drop(assembled);
        drop(store);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(feature = "tool-files")]
    #[tokio::test]
    async fn static_file_tools_bind_workspace_root_capabilities_to_host_workspace_handle() {
        let dir = std::env::temp_dir().join(format!("oms-next-ws-handle-{}", std::process::id()));
        fs::remove_dir_all(&dir).ok();
        fs::create_dir_all(&dir).unwrap();
        let store = StoreManager::new(
            dir.clone(),
            HostGrantStore::open_for_data_dir(&dir).unwrap(),
        );
        let registered = std::sync::Mutex::new(Vec::<Arc<dyn Tool>>::new());
        let capture = |tool: Arc<dyn Tool>| {
            registered.lock().unwrap().push(Arc::clone(&tool));
            tool
        };
        let epochs = LiveEpochFence::initial();
        let redactor = test_redactor();
        let assembled = assemble_tools(
            &ToolPackPreset::parse("files"),
            &dir,
            true,
            &dir,
            &store,
            &ExecutionContextScope::UserGlobal,
            PolicyEpoch::initial(),
            &AuthorizationDomain::new("test").unwrap(),
            Arc::new(ConfinedFsCapBroker::new(epochs.clone())),
            &epochs,
            &redactor,
            &[],
            false,
            #[cfg(feature = "mesh")]
            &[],
            &OmsNextConfig::default(),
            false,
            &capture,
        )
        .await
        .unwrap();

        let expected = workspace_handle().unwrap();
        let tools = registered.into_inner().unwrap();
        assert_eq!(assembled.active_tool_ids, ["list_dir", "read_file"]);
        for tool in tools {
            let descriptor = tool.descriptor();
            let tool_id = descriptor.tool_id;
            let caps = descriptor.required_capabilities;
            assert!(
                caps.iter().any(|cap| matches!(
                    cap,
                    CapabilitySpec::FsRead { root_handle, .. } if root_handle == &expected
                )),
                "{tool_id} must declare host workspace handle `{}`: {caps:?}",
                expected.as_str()
            );
            let inv_caps = tool
                .invocation_capabilities(&serde_json::json!({
                    "root_handle": expected.as_str(),
                    "path": "notes.txt"
                }))
                .unwrap();
            assert!(
                inv_caps.iter().all(|cap| match cap {
                    CapabilitySpec::FsRead { root_handle, .. }
                    | CapabilitySpec::FsWrite { root_handle, .. } => root_handle == &expected,
                    _ => true,
                }),
                "{tool_id} invocation capabilities must use `{}`: {inv_caps:?}",
                expected.as_str()
            );
        }

        drop(assembled);
        drop(store);
        fs::remove_dir_all(&dir).unwrap();
    }
}
