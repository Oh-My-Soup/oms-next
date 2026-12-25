//! Registers the tools of a session: the packs that are compiled in, and modules from a store.

#[cfg(test)]
mod tests;

use std::{collections::BTreeSet, path::Path, sync::Arc};

#[cfg(any(
    feature = "async-jobs",
    feature = "mesh",
    feature = "middleware-advanced",
    feature = "tool-ast",
    feature = "tool-board",
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-desktop",
    feature = "tool-docs",
    feature = "tool-edit",
    feature = "tool-eval",
    feature = "tool-files",
    feature = "tool-forge",
    feature = "tool-git",
    feature = "tool-interact",
    feature = "tool-lsp",
    feature = "tool-re-disasm",
    feature = "tool-shell",
    feature = "tool-ssh",
    feature = "tool-web"
))]
use async_trait::async_trait;
use oms_contracts::{AuthorizationDomain, ExecutionContextScope, PolicyEpoch};
#[cfg(any(
    feature = "async-jobs",
    feature = "mesh",
    feature = "middleware-advanced",
    feature = "tool-ast",
    feature = "tool-board",
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-desktop",
    feature = "tool-docs",
    feature = "tool-edit",
    feature = "tool-eval",
    feature = "tool-files",
    feature = "tool-forge",
    feature = "tool-git",
    feature = "tool-interact",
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
    feature = "async-jobs",
    feature = "mesh",
    feature = "middleware-advanced",
    feature = "tool-ast",
    feature = "tool-board",
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-desktop",
    feature = "tool-docs",
    feature = "tool-edit",
    feature = "tool-eval",
    feature = "tool-files",
    feature = "tool-forge",
    feature = "tool-git",
    feature = "tool-interact",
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
    feature = "async-jobs",
    feature = "mesh",
    feature = "middleware-advanced",
    feature = "tool-ast",
    feature = "tool-board",
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-desktop",
    feature = "tool-docs",
    feature = "tool-edit",
    feature = "tool-eval",
    feature = "tool-files",
    feature = "tool-forge",
    feature = "tool-git",
    feature = "tool-interact",
    feature = "tool-lsp",
    feature = "tool-re-disasm",
    feature = "tool-shell",
    feature = "tool-ssh",
    feature = "tool-web"
))]
use oms_store::with_workspace_handle;
#[cfg(any(
    feature = "async-jobs",
    feature = "mesh",
    feature = "middleware-advanced",
    feature = "tool-ast",
    feature = "tool-board",
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-desktop",
    feature = "tool-docs",
    feature = "tool-edit",
    feature = "tool-eval",
    feature = "tool-files",
    feature = "tool-forge",
    feature = "tool-git",
    feature = "tool-interact",
    feature = "tool-lsp",
    feature = "tool-re-disasm",
    feature = "tool-shell",
    feature = "tool-ssh",
    feature = "tool-web"
))]
use serde_json::Value;

#[cfg(feature = "context-discovery")]
use super::assembly_ext::append_planned_ext_tool_ids;
#[cfg(feature = "tool-board")]
use super::board_database;
#[cfg(feature = "tool-web")]
use super::web;
use super::{all_tool_infos, assembly_ext::register_extension_pack, normalize_tool_pack_name};
#[cfg(feature = "tool-files")]
use super::{assembly_ext::register_files_pack, build_authority_layers};
#[cfg(any(
    feature = "async-jobs",
    feature = "mesh",
    feature = "middleware-advanced",
    feature = "tool-ast",
    feature = "tool-board",
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-desktop",
    feature = "tool-docs",
    feature = "tool-edit",
    feature = "tool-eval",
    feature = "tool-files",
    feature = "tool-forge",
    feature = "tool-git",
    feature = "tool-interact",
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
    config::{ExecutionModeChoice, OmsNextConfig, OmsResult, ToolPackPreset},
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
    #[cfg(all(feature = "middleware-core", feature = "tool-board"))]
    pub board_store: Option<oms_tool_board::BoardStore>,
    pub active_tool_ids: Vec<String>,
    pub skipped_notices: Vec<String>,
}

/// Whether a session with this selection gets the tools of `pack`, if they are compiled in.
#[cfg(any(feature = "mesh", feature = "tool-board"))]
pub(crate) fn has_tool_pack(preset: &ToolPackPreset, pack: &str) -> bool {
    requested_tool_packs(preset, &mut Vec::new()).contains(&pack)
}

/// Compute expected static tool IDs for `preset` without side effects so workspace context
/// discovery can render `# Tool Inventory` before provider construction.
#[cfg(feature = "context-discovery")]
#[cfg_attr(
    not(any(
        feature = "async-jobs",
        feature = "mesh",
        feature = "middleware-advanced",
        feature = "tool-ast",
        feature = "tool-board",
        feature = "tool-browser",
        feature = "tool-dap",
        feature = "tool-desktop",
        feature = "tool-docs",
        feature = "tool-edit",
        feature = "tool-eval",
        feature = "tool-files",
        feature = "tool-forge",
        feature = "tool-git",
        feature = "tool-interact",
        feature = "tool-lsp",
        feature = "tool-re-disasm",
        feature = "tool-shell",
        feature = "tool-ssh",
        feature = "tool-web"
    )),
    expect(unused_mut, reason = "no static tool packs are compiled in this build")
)]
pub(crate) fn planned_tool_ids(
    preset: &ToolPackPreset,
    expose_workspace_root: bool,
    #[cfg(feature = "mesh")] swarm_tools: &[Arc<dyn Tool>],
) -> Vec<String> {
    let mut ids = BTreeSet::new();
    let mut ignored = Vec::new();
    let catalog = all_tool_infos();
    for pack in requested_tool_packs(preset, &mut ignored) {
        if catalog
            .iter()
            .any(|info| info.short_name == pack && !info.compiled)
        {
            continue;
        }
        if !expose_workspace_root && home_directory_notice(pack).is_some() {
            continue;
        }
        match pack {
            #[cfg(feature = "tool-files")]
            "files" => {
                ids.insert("read_file".to_owned());
                ids.insert("list_dir".to_owned());
                let allow_write = workspace_handle().is_ok_and(|ws| {
                    build_authority_layers(&ws, preset, expose_workspace_root)
                        .effective()
                        .flags
                        .fs_write
                });
                if allow_write {
                    ids.insert("write_file".to_owned());
                }
                ids.insert("grep".to_owned());
                ids.insert("glob".to_owned());
                ids.insert("tree".to_owned());
            }
            #[cfg(feature = "tool-edit")]
            "edit" => {
                ids.insert("edit".to_owned());
            }
            #[cfg(feature = "tool-board")]
            "board" => {
                ids.insert("beads".to_owned());
                ids.insert("board".to_owned());
            }
            #[cfg(feature = "tool-shell")]
            "shell" => {
                ids.insert("shell".to_owned());
            }
            #[cfg(feature = "tool-lsp")]
            "lsp" => {
                ids.insert("lsp".to_owned());
            }
            #[cfg(feature = "tool-dap")]
            "dap" => {
                ids.insert("debug".to_owned());
            }
            #[cfg(feature = "tool-re-disasm")]
            "re-disasm" => {
                ids.insert("disasm".to_owned());
            }
            #[cfg(feature = "tool-ssh")]
            "ssh" => {
                ids.insert("ssh".to_owned());
            }
            #[cfg(feature = "tool-browser")]
            "browser" => {
                ids.insert("browser".to_owned());
                ids.insert("browser_evaluate".to_owned());
            }
            #[cfg(feature = "tool-desktop")]
            "desktop" => {
                ids.insert("desktop_observe".to_owned());
                ids.insert("desktop".to_owned());
            }
            #[cfg(feature = "tool-web")]
            "web" => {
                ids.insert("fetch".to_owned());
                ids.insert("web_search".to_owned());
            }
            #[cfg(feature = "mesh")]
            "mesh" => {
                for tool in swarm_tools {
                    ids.insert(tool.descriptor().tool_id);
                }
            }
            other => append_planned_ext_tool_ids(other, &mut ids),
        }
    }
    ids.into_iter().collect()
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
            "git",
            "forge",
            "ast",
            "docs",
            "eval",
            "interact",
            "async-jobs",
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
        "git" => Some("Skipped `git`: disabled while launched from `$HOME`."),
        "ast" => Some("Skipped `ast`: disabled while launched from `$HOME`."),
        "docs" => Some("Skipped `docs`: disabled while launched from `$HOME`."),
        "eval" => Some("Skipped `eval`: disabled while launched from `$HOME`."),
        _ => None,
    }
}

/// Changes a tool before a session gets it.
pub(super) type Adapt<'a> = &'a (dyn Fn(Arc<dyn Tool>) -> Arc<dyn Tool> + Sync);

/// Binds static tool capabilities that declare the published `workspace-root` placeholder handle
/// to the host's registered workspace handle (`workspace`), matching what `oms-store` does when
/// loading store modules and keeping `root_handle` validation strict (no untrusted argument
/// rewriting).
#[cfg(any(
    feature = "async-jobs",
    feature = "mesh",
    feature = "middleware-advanced",
    feature = "tool-ast",
    feature = "tool-board",
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-desktop",
    feature = "tool-docs",
    feature = "tool-edit",
    feature = "tool-eval",
    feature = "tool-files",
    feature = "tool-forge",
    feature = "tool-git",
    feature = "tool-interact",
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
    feature = "async-jobs",
    feature = "mesh",
    feature = "middleware-advanced",
    feature = "tool-ast",
    feature = "tool-board",
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-desktop",
    feature = "tool-docs",
    feature = "tool-edit",
    feature = "tool-eval",
    feature = "tool-files",
    feature = "tool-forge",
    feature = "tool-git",
    feature = "tool-interact",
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
    feature = "async-jobs",
    feature = "mesh",
    feature = "middleware-advanced",
    feature = "tool-ast",
    feature = "tool-board",
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-desktop",
    feature = "tool-docs",
    feature = "tool-edit",
    feature = "tool-eval",
    feature = "tool-files",
    feature = "tool-forge",
    feature = "tool-git",
    feature = "tool-interact",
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
    feature = "async-jobs",
    feature = "mesh",
    feature = "middleware-advanced",
    feature = "tool-ast",
    feature = "tool-board",
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-desktop",
    feature = "tool-docs",
    feature = "tool-edit",
    feature = "tool-eval",
    feature = "tool-files",
    feature = "tool-forge",
    feature = "tool-git",
    feature = "tool-interact",
    feature = "tool-lsp",
    feature = "tool-re-disasm",
    feature = "tool-shell",
    feature = "tool-ssh",
    feature = "tool-web"
))]
pub(super) fn register(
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
        feature = "tool-files",
        feature = "tool-web",
        any(
            feature = "tool-browser",
            feature = "tool-dap",
            feature = "tool-lsp",
            feature = "tool-shell",
            feature = "tool-ssh"
        )
    )),
    expect(
        unused_variables,
        reason = "only specific tool packs use data_dir, epochs, redactor, config, read_only_mode, or automatic_approval"
    )
)]
pub(crate) async fn assemble_tools(
    preset: &ToolPackPreset,
    workspace: &Path,
    expose_workspace_root: bool,
    mode: ExecutionModeChoice,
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
        not(any(feature = "tool-browser", feature = "tool-dap", feature = "tool-lsp")),
        expect(unused_mut, reason = "only these tools keep processes running")
    )]
    let mut processes = ToolProcesses::default();
    #[cfg(all(feature = "middleware-core", feature = "tool-board"))]
    let mut active_board_store = None;
    let mut skipped_notices = Vec::new();

    let requested = requested_tool_packs(preset, &mut skipped_notices);
    #[cfg(all(feature = "tool-edit", feature = "tool-files"))]
    let edit_requested = requested.contains(&"edit");
    #[cfg(feature = "tool-edit")]
    let edit_store = oms_tool_edit::EditStore::new();
    #[cfg(feature = "tool-ssh")]
    let shared_ssh_tool = requested.contains(&"ssh").then(|| {
        Arc::new(oms_tool_ssh::SshTool::new(tool_config::ssh_config(
            cfg,
            workspace,
            automatic_approval,
            &mut skipped_notices,
        )))
    });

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
                let allow_file_writes = !mode.is_read_only()
                    && workspace_handle().is_ok_and(|ws| {
                        build_authority_layers(&ws, preset, expose_workspace_root)
                            .effective()
                            .flags
                            .fs_write
                    });
                register_files_pack(
                    &mut registry,
                    adapt,
                    allow_file_writes,
                    #[cfg(feature = "tool-edit")]
                    edit_requested,
                    #[cfg(feature = "tool-edit")]
                    &edit_store,
                    #[cfg(feature = "tool-ssh")]
                    shared_ssh_tool.as_ref(),
                )?;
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
                #[cfg(feature = "middleware-core")]
                {
                    active_board_store = Some(board_store.clone());
                }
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
                if let Some(ssh_tool) = shared_ssh_tool.as_ref() {
                    let cloned = Arc::clone(ssh_tool);
                    register(&mut registry, adapt, "ssh", cloned)?;
                }
            }
            #[cfg(feature = "tool-browser")]
            "browser" => {
                let cdp_url = std::env::var("OMS_BROWSER_CDP_URL")
                    .ok()
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty());
                let (browser_tool, eval_tool, supervisor) = tool_config::browser_tools(
                    cfg,
                    cdp_url,
                    expose_workspace_root.then_some(workspace),
                    data_dir,
                    automatic_approval,
                    &mut skipped_notices,
                );
                processes.watch_browser(supervisor);
                register(&mut registry, adapt, "browser", Arc::new(browser_tool))?;
                register(
                    &mut registry,
                    adapt,
                    oms_tool_browser::BROWSER_EVALUATE_TOOL_ID,
                    Arc::new(eval_tool),
                )?;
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
                if let Some(allowlist) = &cfg.mcp.only_mcp {
                    opts = opts.with_only_mcp(allowlist.iter().cloned());
                }
                let user_cfg_dir = oms_platform_user::config_home().map(|dir| dir.join("oms-next"));
                let discovered = oms_tool_mcp_bridge::discover_mcp_configs_with_options(
                    expose_workspace_root.then_some(workspace),
                    user_cfg_dir.as_deref(),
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
            other => register_extension_pack(
                other,
                &mut registry,
                adapt,
                workspace,
                data_dir,
                auth_domain,
                epochs,
                redactor,
                &mut skipped_notices,
            )?,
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
        #[cfg(all(feature = "middleware-core", feature = "tool-board"))]
        board_store: active_board_store,
        active_tool_ids,
        skipped_notices,
    })
}
