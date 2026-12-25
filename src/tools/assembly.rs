//! Registers the tools of a session: the packs that are compiled in, and modules from a store.

#[cfg(test)]
mod tests;

use std::{collections::BTreeSet, path::Path, sync::Arc};

use oms_contracts::{AuthorizationDomain, ExecutionContextScope, PolicyEpoch, SessionId};
use oms_kernel::CapabilitySet;
use oms_runtime::{RuntimeError, ToolHost, ToolRegistry, WasmComponentConfig};
use oms_sdk::Tool;
use oms_security_runtime::{ConfinedFsCapBroker, LiveEpochFence, StreamingLiteralRedactor};
use oms_storage_sqlite::SqliteSessionStore;
use oms_store::StoreManager;

#[cfg(feature = "context-discovery")]
use super::assembly_ext::append_planned_ext_tool_ids;
#[cfg(feature = "tool-files")]
use super::assembly_ext::{FilesPackContext, register_files_pack};
#[cfg(feature = "tool-board")]
use super::board_database;
#[cfg(feature = "tool-mcp-bridge")]
use super::mcp;
#[cfg(feature = "tool-web")]
use super::web;
#[cfg(any(
    feature = "a2a",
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
    feature = "tool-mcp-bridge",
    feature = "tool-re-disasm",
    feature = "tool-shell",
    feature = "tool-ssh",
    feature = "tool-web"
))]
use super::workspace_handle::bind_workspace_handle;
use super::{
    all_tool_infos,
    assembly_ext::{ExtensionPackContext, register_extension_pack},
    normalize_tool_pack_name,
};
#[cfg(any(
    feature = "a2a",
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
    feature = "tool-mcp-bridge",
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
    #[cfg(all(feature = "middleware-core", feature = "tool-board"))]
    pub board_store: Option<oms_tool_board::BoardStore>,
    pub active_tool_ids: Vec<String>,
    pub skipped_notices: Vec<String>,
}

/// Whether a session with this selection gets the tools of `pack`, if they are compiled in.
#[cfg(any(
    feature = "context-discovery",
    feature = "mesh",
    feature = "tool-board"
))]
pub(crate) fn has_tool_pack(preset: &ToolPackPreset, pack: &str) -> bool {
    requested_tool_packs(preset, &mut Vec::new()).contains(&pack)
}

/// Compute expected static tool IDs for `preset` without side effects so workspace context
/// discovery can render `# Tool Inventory` before provider construction.
#[cfg(feature = "context-discovery")]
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

pub(crate) fn requested_tool_packs(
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
            "a2a",
            "middleware-advanced",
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

#[cfg(any(
    feature = "a2a",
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
    feature = "tool-mcp-bridge",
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
    let bound = bind_workspace_handle(tool, host_handle);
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
        feature = "tool-mcp-bridge",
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
        reason = "only specific tool packs use session_store, session_id, parent_caps, data_dir, epochs, redactor, config, mode, or automatic_approval"
    )
)]
pub(crate) async fn assemble_tools(
    preset: &ToolPackPreset,
    workspace: &Path,
    expose_workspace_root: bool,
    data_dir: &Path,
    session_store: &SqliteSessionStore,
    session_id: SessionId,
    store_mgr: &StoreManager,
    context_scope: &ExecutionContextScope,
    policy_epoch: PolicyEpoch,
    auth_domain: &AuthorizationDomain,
    parent_caps: CapabilitySet,
    fs_broker: Arc<ConfinedFsCapBroker>,
    epochs: &LiveEpochFence,
    redactor: &StreamingLiteralRedactor,
    #[cfg(all(feature = "context-discovery", feature = "tool-files"))] context_uri_resolver: Option<
        Arc<dyn oms_tool_files::InternalUriResolver>,
    >,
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
        not(any(
            feature = "tool-browser",
            feature = "tool-dap",
            feature = "tool-lsp",
            feature = "tool-mcp-bridge"
        )),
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
                register_files_pack(
                    &mut registry,
                    adapt,
                    &FilesPackContext {
                        session_store,
                        session_id,
                        #[cfg(feature = "context-discovery")]
                        context_uri_resolver: context_uri_resolver.as_ref(),
                        #[cfg(feature = "tool-edit")]
                        edit_requested,
                        #[cfg(feature = "tool-edit")]
                        edit_store: &edit_store,
                        #[cfg(feature = "tool-ssh")]
                        ssh_tool: shared_ssh_tool.as_ref(),
                    },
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
                let web_tools = web::build_web_tools(epochs.clone(), redactor)?;
                skipped_notices.extend(web_tools.notices);
                register(&mut registry, adapt, "fetch", web_tools.fetch)?;
                if let Some(search_tool) = web_tools.search {
                    register(&mut registry, adapt, "web_search", search_tool)?;
                }
            }
            #[cfg(feature = "tool-mcp-bridge")]
            "mcp" => {
                let connected = mcp::connect_discovered_mcp_servers(
                    workspace,
                    expose_workspace_root,
                    session_id,
                    auth_domain,
                    parent_caps,
                    epochs,
                    redactor,
                    cfg,
                )
                .await;
                skipped_notices.extend(connected.notices);
                for principal in connected.principals {
                    processes.watch_mcp_principal(principal);
                }
                for tool in connected.tools {
                    let tool_id = tool.descriptor().tool_id;
                    register(&mut registry, adapt, &tool_id, tool)?;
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
                ExtensionPackContext {
                    workspace,
                    data_dir,
                    auth_domain,
                    epochs,
                    redactor,
                    skipped_notices: &mut skipped_notices,
                },
            )?,
        }
    }

    if allow_store_modules {
        let modules = SessionStoreModules {
            store_mgr,
            context_scope,
            policy_epoch,
            auth_domain,
            fs_broker,
        };
        let loaded = modules
            .load_explicit(explicit_store_modules, &mut host, &mut registry)
            .await?;
        modules
            .load_active(loaded, &mut host, &mut registry, &mut skipped_notices)
            .await;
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

/// The local store of a session, and the grants that its modules are checked against.
struct SessionStoreModules<'a> {
    store_mgr: &'a StoreManager,
    context_scope: &'a ExecutionContextScope,
    policy_epoch: PolicyEpoch,
    auth_domain: &'a AuthorizationDomain,
    fs_broker: Arc<ConfinedFsCapBroker>,
}

impl SessionStoreModules<'_> {
    async fn load(
        &self,
        module_id: &str,
        host: &mut ToolHost,
        registry: &mut ToolRegistry,
    ) -> Result<(), RuntimeError> {
        host.load_active_from_store_any(
            self.store_mgr,
            module_id,
            self.context_scope,
            self.policy_epoch,
            self.auth_domain,
            Arc::clone(&self.fs_broker),
            WasmComponentConfig::default(),
            registry,
        )
        .await
        .map(|_| ())
    }

    /// Load the modules that the user named (`ConfinedNative` RPC and `ConfinedComponent` Wasm),
    /// and return their IDs. The first one that fails ends all modules of `host`.
    async fn load_explicit(
        &self,
        module_ids: &[String],
        host: &mut ToolHost,
        registry: &mut ToolRegistry,
    ) -> OmsResult<BTreeSet<String>> {
        let mut loaded = BTreeSet::new();
        for module_id in module_ids {
            let module_id = module_id.trim();
            if module_id.is_empty() || !loaded.insert(module_id.to_owned()) {
                continue;
            }
            let Err(error) = self.load(module_id, host, registry).await else {
                continue;
            };

            let cleanup = match host.shutdown_all().await {
                Ok(()) => String::new(),
                Err(cleanup_error) => format!(" (cleanup error: {cleanup_error})"),
            };
            return Err(format!(
                "failed to load verified confined store module `{module_id}`: {error}{cleanup}"
            ));
        }
        Ok(loaded)
    }

    /// Load every authorized active module of the store that is not in `loaded` yet. One that
    /// fails is left out with a notice.
    async fn load_active(
        &self,
        mut loaded: BTreeSet<String>,
        host: &mut ToolHost,
        registry: &mut ToolRegistry,
        skipped_notices: &mut Vec<String>,
    ) {
        let profile = match self.store_mgr.show_profile(self.context_scope) {
            Ok(profile) => profile,
            Err(error) => {
                skipped_notices.push(format!(
                    "Skipped every active store module: the installed profile cannot be read: {error}"
                ));
                return;
            }
        };

        for active in profile.active_modules {
            let module_id = active.identity.module_id.as_str();
            if !active.grant_check.is_authorized() || !loaded.insert(module_id.to_owned()) {
                continue;
            }
            if let Err(error) = self.load(module_id, host, registry).await {
                skipped_notices.push(format!(
                    "Skipped auto-loading active store module `{module_id}`: {error}"
                ));
            }
        }
    }
}
