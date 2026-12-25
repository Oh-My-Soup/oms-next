//! End-to-end modular `SessionCoordinator` runtime stack assembly and secret redaction helpers
//! for `oms-next`.
//!
//! # Security Invariants
//! - `#![forbid(unsafe_code)]`
//! - Every optional subsystem (`memory-mnemopi`, `observer-observational`, `middleware-core`,
//!   `mesh`, `tool-board`) is strictly `#[cfg(feature = "...")]`-gated with zero dead code or
//!   unused imports across lean and full feature combinations.
//! - Workspace confinement (`resolve_workspace_policy` + `HostGrantStore::assert_outside_project`),
//!   live epoch fencing, brokered credentials, and streaming secret redaction are always enforced.

#![forbid(unsafe_code)]

mod approval_rules;
#[cfg(all(feature = "middleware-core", feature = "tool-board"))]
mod board_hook;
mod launch_options;
#[cfg(all(feature = "middleware-core", feature = "tool-lsp"))]
mod lsp_hook;
mod memory;
#[cfg(feature = "middleware-core")]
pub(crate) mod middleware;
mod observer;
mod role;
mod setup;
#[cfg(feature = "mesh")]
mod swarm_connection;
#[cfg(all(
    feature = "frontend-tui",
    feature = "observer-observational",
    feature = "provider-ollama"
))]
#[cfg(test)]
mod tests;

use std::{path::PathBuf, sync::Arc, time::Duration};

use oms_contracts::{AuthorizationDomain, BranchId, EngineEvent, SessionId};
use oms_platform_user::private::create_dir_all;
use oms_runtime::{
    AutoApproveTrustedChannel, CompactionPolicyConfig, ContributionBlobLoader, RuntimeError,
    SessionCoordinator, SessionCoordinatorConfig, ToolHost, TurnSummary,
};
use oms_sdk::{CancelSignal, Tool, TrustedApprovalChannel};
use oms_security_runtime::{
    BrokeredRoot, ConfinedFsCapBroker, DEFAULT_MAX_WRITE_BYTES, StreamingLiteralRedactor,
};
use oms_store::StoreManager;
use tokio::sync::broadcast;

pub use self::launch_options::{
    GoalLaunchBudget, RuntimeLaunchOptions, parse_duration_ms_flag, parse_usd_micros_flag,
};
#[cfg(all(
    feature = "middleware-core",
    any(feature = "tool-lsp", feature = "tool-board")
))]
use self::middleware::core_middleware_identity;
#[cfg(feature = "middleware-core")]
use self::middleware::{
    CompanionMiddlewares, MiddlewareBlobResolvers, build_goal_tool, connect_core_middlewares,
};
#[cfg(any(
    feature = "frontend-acp",
    feature = "frontend-rpc",
    feature = "frontend-tui"
))]
pub(crate) use self::setup::allocate_next_session_id;
#[cfg(any(
    feature = "frontend-acp",
    feature = "frontend-rpc",
    feature = "frontend-tui",
    feature = "mesh"
))]
use self::setup::wait_for_background_storage;
#[cfg(feature = "mesh")]
pub(crate) use self::{approval_rules::is_denied_tool, swarm_connection::SubagentSession};
use self::{
    approval_rules::{approval_policy, unknown_denied_tools},
    memory::{CompositeContributionBlobLoader, connect_memory},
    observer::{ObserverConnection, connect_observer},
    setup::{OpenStores, choose_session, open_stores, render_system_instructions, start_session},
};
pub(crate) use self::{
    observer::{ObserverLossReport, is_wss_url, last_observer_losses, resolve_observer_ws_url},
    role::{Client, MeshKeeper, StackRole},
    setup::{scrub_with_redactor, workspace_handle},
};
#[cfg(feature = "mesh")]
use crate::mesh_host::{Agent, MainMember};
use crate::{
    config::{self, ExecutionModeChoice, OmsNextConfig},
    daemon_client::DaemonSessionLease,
    mesh_options::MeshSettings,
    providers::{self, ResolvedProviderSpec, Routing, ThinkingDeltaHook},
    tool_processes::ToolProcesses,
    tools,
};

/// Longest wait at the end of a session for the memory backend and the observer's server to take
/// the last records. Memory records that are left over stay in the outbox and are delivered when
/// the session is resumed.
const SESSION_FLUSH_LIMIT: Duration = Duration::from_secs(2);
/// Longest wait at the end of a session for tools whose call was dropped. Windows ends the program
/// about five seconds after its window was closed.
const LATE_ANSWER_LIMIT: Duration = Duration::from_secs(if cfg!(windows) { 1 } else { 2 });
/// Longest time that [`ActiveRuntimeStack::shut_down`] takes before it stops the tools.
pub(crate) const SESSION_SAVE_LIMIT: Duration =
    LATE_ANSWER_LIMIT.saturating_add(SESSION_FLUSH_LIMIT);

/// How often a new session picks another ID after a program that started at the same time took its
/// ID.
const NEW_SESSION_ID_ATTEMPTS: u32 = 16;

/// Why a session did not start.
#[derive(Debug)]
pub(crate) enum StackError {
    /// The session that was asked for does not exist.
    SessionNotFound(String),
    /// The session exists, but has nothing on the branch that was asked for.
    BranchNotFound(String),
    /// The ID was free when this session chose it, and is now in use.
    SessionIdTaken(String),
    Other(String),
}

impl From<String> for StackError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl From<StackError> for String {
    fn from(error: StackError) -> Self {
        match error {
            StackError::SessionNotFound(message)
            | StackError::BranchNotFound(message)
            | StackError::SessionIdTaken(message)
            | StackError::Other(message) => message,
        }
    }
}

/// What went wrong while a session was closed.
#[derive(Debug, Default)]
pub(crate) struct ShutdownReport {
    /// What the observer lost. `None` if it has no server to send events to.
    pub observer_losses: Option<ObserverLossReport>,
    /// The steps that failed. All other steps still ran.
    pub errors: Vec<String>,
}

impl ShutdownReport {
    /// Texts for the user, empty if there is nothing to tell.
    #[cfg(any(
        feature = "frontend-acp",
        feature = "frontend-rpc",
        feature = "frontend-tui",
        feature = "mesh"
    ))]
    pub(crate) fn notices(&self) -> Vec<String> {
        self.errors
            .iter()
            .map(|error| format!("Cleanup warning: {error}"))
            .chain(
                self.observer_losses
                    .as_ref()
                    .and_then(ObserverLossReport::notice),
            )
            .collect()
    }
}

/// Live wired runtime stack ready for CLI, TUI, or ACP turn execution.
pub(crate) struct ActiveRuntimeStack {
    pub coordinator: SessionCoordinator,
    pub tool_host: ToolHost,
    tool_processes: ToolProcesses,
    observer: ObserverConnection,
    daemon_lease: Option<DaemonSessionLease>,
    pub provider_spec: ResolvedProviderSpec,
    /// For the options of the next runtime of this session, so that it runs on the same target.
    #[cfg_attr(
        not(any(
            feature = "frontend-acp",
            feature = "frontend-rpc",
            feature = "frontend-tui"
        )),
        expect(dead_code, reason = "only these start another runtime for a session")
    )]
    pub routing: Routing,
    pub redactor: StreamingLiteralRedactor,
    pub active_tool_ids: Vec<String>,
    pub skipped_notices: Vec<String>,
    #[cfg_attr(
        not(feature = "frontend-tui"),
        expect(dead_code, reason = "only the terminal UI shows it")
    )]
    pub memory_label: String,
    #[cfg_attr(
        not(feature = "frontend-tui"),
        expect(dead_code, reason = "only the terminal UI shows it")
    )]
    pub observer_label: String,
    #[cfg_attr(
        not(feature = "frontend-tui"),
        expect(dead_code, reason = "only the terminal UI shows it")
    )]
    pub mode: ExecutionModeChoice,
    pub session_id: SessionId,
    pub branch_id: BranchId,
    pub data_dir: PathBuf,
    #[cfg(feature = "middleware-core")]
    #[cfg_attr(
        not(feature = "frontend-tui"),
        expect(dead_code, reason = "read by interactive terminal UI commands")
    )]
    pub ttsr_engine: Arc<oms_middleware_core::TtsrRuleEngine>,
    #[cfg(feature = "middleware-core")]
    #[cfg_attr(
        not(feature = "frontend-tui"),
        expect(dead_code, reason = "read by interactive terminal UI commands")
    )]
    pub workspace_ttsr_engine: Option<Arc<oms_middleware_core::TtsrRuleEngine>>,
    #[cfg(feature = "middleware-core")]
    #[cfg_attr(
        not(feature = "frontend-tui"),
        expect(dead_code, reason = "read by interactive terminal UI commands")
    )]
    pub goal_controller: Option<oms_middleware_core::GoalController>,
    /// The place of the main agent in its swarm.
    #[cfg(feature = "mesh")]
    pub swarm: Option<MainMember>,
}

impl ActiveRuntimeStack {
    /// The events that the trajectory observer lost so far, or `None` if it has no server to
    /// send them to.
    pub(crate) fn observer_losses(&self) -> Option<ObserverLossReport> {
        self.observer
            .losses(self.session_id, self.coordinator.observer_losses())
    }

    /// Run one turn. If the agent has a swarm, the turn also brings what others have written to it.
    pub(crate) async fn run_turn(
        &mut self,
        prompt: &str,
        cancel: CancelSignal,
    ) -> Result<TurnSummary, RuntimeError> {
        #[cfg(feature = "mesh")]
        if let Some(member) = &mut self.swarm {
            let turn = member.run_turn(&mut self.coordinator, &self.redactor, prompt, cancel);
            return Box::pin(turn).await;
        }
        self.coordinator.run_turn_cancellable(prompt, cancel).await
    }

    /// End the subagents, record late answers of tools, deliver finished exchanges to the memory
    /// backend, gracefully shut down the trajectory observer worker and all confined tools, then
    /// drop the coordinator and wait for its background storage tasks (such as resumed-session
    /// blob collection and the retention worker) to release their SQLite handles.
    ///
    /// What the observer lost is also saved for `oms-next doctor`.
    ///
    /// Always runs every teardown step even if an earlier step returns an error, collecting all
    /// errors so no child process or background task leaks.
    #[cfg(any(
        feature = "frontend-acp",
        feature = "frontend-rpc",
        feature = "frontend-tui"
    ))]
    pub(crate) async fn close(self) -> ShutdownReport {
        let mut report = ShutdownReport::default();
        Box::pin(self.close_with_report(&mut report)).await;
        report
    }

    /// Like [`Self::close`], filling `report` step by step before dropping the coordinator and
    /// waiting for background storage tasks to release their SQLite handles.
    #[cfg(any(
        feature = "frontend-acp",
        feature = "frontend-rpc",
        feature = "frontend-tui",
        feature = "mesh"
    ))]
    pub(crate) async fn close_with_report(mut self, report: &mut ShutdownReport) {
        let events = self.coordinator.subscribe_events();
        Box::pin(self.shut_down(report)).await;
        drop(self);
        wait_for_background_storage(events, SESSION_FLUSH_LIMIT).await;
    }

    /// Run teardown steps without consuming `self`, filling `report` step by step so a caller
    /// that stops waiting still has what was recorded so far.
    pub(crate) async fn shut_down(&mut self, report: &mut ShutdownReport) {
        #[cfg(feature = "mesh")]
        let subagents_end = async {
            if let Some(member) = self.swarm.take() {
                member.close(LATE_ANSWER_LIMIT).await;
            }
        };
        #[cfg(not(feature = "mesh"))]
        let subagents_end = std::future::ready(());
        // A stopped tool cannot answer any more.
        let (recorded, ()) = tokio::join!(
            Box::pin(self.coordinator.finish_late_evidence(LATE_ANSWER_LIMIT)),
            subagents_end
        );
        if let Err(err) = recorded {
            report
                .errors
                .push(format!("late tool answers were not recorded: {err}"));
        }

        let (drained, ()) = tokio::join!(
            tokio::time::timeout(
                SESSION_FLUSH_LIMIT,
                self.coordinator.drain_pending_retention(),
            ),
            self.observer.shutdown()
        );
        if let Ok(Err(err)) = drained {
            report.errors.push(format!("memory delivery failed: {err}"));
        }

        report.observer_losses = self.observer_losses();
        if let Some(losses) = &report.observer_losses {
            if let Err(err) = losses.save(&self.data_dir) {
                report.errors.push(err);
            }
        }

        if let Err(err) = self.coordinator.tools().shutdown_confined_tools().await {
            report
                .errors
                .push(format!("confined tool registry shutdown failed: {err}"));
        }
        if let Err(err) = self.tool_host.shutdown_all().await {
            report
                .errors
                .push(format!("tool host shutdown failed: {err}"));
        }
        if let Err(err) = self.tool_processes.end_session(self.session_id).await {
            report.errors.push(err);
        }
        if let Some(lease) = self.daemon_lease.take() {
            lease.release().await;
        }
    }
}

/// Assemble and initialize a complete durable [`ActiveRuntimeStack`] from persistent config
/// and launch overrides.
pub(crate) async fn build_runtime_stack(
    cfg: &OmsNextConfig,
    opts: &RuntimeLaunchOptions,
    approval_channel: Arc<dyn TrustedApprovalChannel>,
    event_tx: Option<broadcast::Sender<EngineEvent>>,
    thinking_hook: Option<ThinkingDeltaHook>,
    role: StackRole<'_>,
) -> Result<ActiveRuntimeStack, StackError> {
    let mut attempt = 1;
    loop {
        let built = Box::pin(try_build_runtime_stack(
            cfg,
            opts,
            Arc::clone(&approval_channel),
            event_tx.clone(),
            thinking_hook.clone(),
            role,
        ))
        .await;
        match built {
            // The ID is part of the provider and the tools, so a new one needs a new stack.
            Err(StackError::SessionIdTaken(_))
                if opts.session_id.is_none() && attempt < NEW_SESSION_ID_ATTEMPTS =>
            {
                attempt += 1;
            }
            built => return built,
        }
    }
}

async fn try_build_runtime_stack(
    cfg: &OmsNextConfig,
    opts: &RuntimeLaunchOptions,
    approval_channel: Arc<dyn TrustedApprovalChannel>,
    event_tx: Option<broadcast::Sender<EngineEvent>>,
    thinking_hook: Option<ThinkingDeltaHook>,
    role: StackRole<'_>,
) -> Result<ActiveRuntimeStack, StackError> {
    if matches!(opts.session_id, Some(0)) {
        return Err("--session-id must be >= 1".to_owned().into());
    }
    if matches!(opts.branch_id, Some(0)) {
        return Err("--branch-id must be >= 1".to_owned().into());
    }
    if opts.require_existing_session && opts.session_id.is_none() {
        return Err(StackError::SessionNotFound(
            "session not found: missing session_id for existing session load".to_owned(),
        ));
    }

    // 1. Resolve workspace confinement policy ($HOME protection + fail-closed data_dir check).
    let (context_scope, expose_workspace_root) = config::resolve_workspace_policy_with_allow_home(
        &opts.workspace,
        &opts.data_dir,
        opts.explicit_data_dir,
        cfg.allow_home,
    )?;

    // A new folder must not inherit rules that let other users write to it. An existing one may be
    // a link.
    if !opts.data_dir.is_dir() {
        create_dir_all(&opts.data_dir).map_err(|error| {
            format!(
                "failed to create OMS data directory `{}`: {error}",
                opts.data_dir.display()
            )
        })?;
    }

    // 2. Open durable SQLite WAL session store and context-bound host grant store.
    let OpenStores {
        sessions: session_store,
        grants: grant_store,
        policy_epoch,
        epochs,
    } = open_stores(opts, expose_workspace_root)?;

    // 3. Determine execution mode, tool preset, and least-privilege authority layers BEFORE
    //    registering the confined workspace root so the broker enforces read-only vs write-enabled
    //    defense-in-depth at the OS capability boundary too.
    let mode = opts.mode_override.unwrap_or(cfg.mode);
    let preset = opts
        .tools_override
        .clone()
        .unwrap_or_else(|| cfg.tool_pack());
    let ws_handle = workspace_handle()?;
    let authority_layers = if mode.is_read_only() {
        tools::readonly_fs_authority_layers(expose_workspace_root)
    } else {
        tools::build_authority_layers(&ws_handle, &preset, expose_workspace_root)
    };
    #[cfg(feature = "mesh")]
    let authority_layers = role.authority(authority_layers, &preset);
    let allow_broker_write = expose_workspace_root
        && !mode.is_read_only()
        && authority_layers.effective().flags.fs_write;

    let fs_broker = Arc::new(ConfinedFsCapBroker::new(epochs.clone()));
    if expose_workspace_root {
        let mut workspace_root = BrokeredRoot::open_default(ws_handle.clone(), &opts.workspace)
            .map_err(|error| {
                format!(
                    "failed opening confined workspace root `{}`: {error}",
                    opts.workspace.display()
                )
            })?;
        if allow_broker_write {
            workspace_root = workspace_root.with_write_enabled(DEFAULT_MAX_WRITE_BYTES);
        }
        fs_broker.register_root(workspace_root);
    }

    // 4. Allocate or resume durable `(session_id, branch_id)` and engine ID.
    let (session_id, branch_id, should_recover) = choose_session(&session_store, opts).await?;
    let engine_id = session_store
        .allocate_engine_id()
        .map_err(|error| format!("failed allocating an engine ID: {error}"))?;

    // 4b. Claim an optional coordination lease from `oms-daemon` (fail-closed when
    //     `OMS_DAEMON_SOCKET` is explicitly configured; best-effort otherwise).
    let explicit_daemon_socket = std::env::var_os("OMS_DAEMON_SOCKET").map(PathBuf::from);
    let daemon_auto_spawn = std::env::var("OMS_DAEMON_AUTO_SPAWN")
        .is_ok_and(|val| matches!(val.trim(), "1" | "true" | "TRUE" | "yes"));
    let daemon_lease = DaemonSessionLease::try_claim(
        explicit_daemon_socket.as_deref(),
        session_id,
        engine_id,
        daemon_auto_spawn,
    )
    .await?;

    // 5. Resolve & construct active Slot 1 provider behind scoped credential broker.
    let resolved = providers::resolve_target(cfg, opts, Some(&epochs))?;
    let mut routing = opts.routing.clone();
    routing.pin(resolved.target.clone());

    // 6. Find the swarm of the session. The instructions name the code of its messages.
    let mut mesh_notices = Vec::new();
    let mesh_settings = MeshSettings::new(cfg, &opts.mesh);
    #[cfg(feature = "mesh")]
    let connection = role
        .connect(
            session_id,
            mesh_settings,
            &opts.data_dir,
            &preset,
            opts.approves_unseen(cfg),
            &mut mesh_notices,
        )
        .await;
    #[cfg(not(feature = "mesh"))]
    if mesh_settings.uses_network() {
        mesh_notices.push(crate::modules::format_enable_hint("mesh", None));
    }

    let system_instructions = render_system_instructions(
        mode,
        opts.goal_override.as_deref(),
        &ws_handle,
        expose_workspace_root,
    );
    #[cfg(feature = "mesh")]
    let system_instructions = connection.instructions(system_instructions);

    // 6b. When `context-discovery` is compiled, workspace access is enabled, and this session is
    //     NOT a remote mesh guest, enrich the system instructions BEFORE building the provider so
    //     discovered `AGENTS.md`, skills, and rules reach every provider's wire-level system
    //     instructions override. `skill://` and `rule://` sections are included only when
    //     `read_file` is active with the matching internal URI resolver attached.
    #[cfg(feature = "context-discovery")]
    let mut context_notices = Vec::new();
    #[cfg(all(feature = "context-discovery", feature = "tool-files"))]
    let mut context_uri_resolver: Option<Arc<dyn oms_tool_files::InternalUriResolver>> = None;
    #[cfg(feature = "context-discovery")]
    let system_instructions = if expose_workspace_root
        && role.prompt_role() != crate::context_discovery::PromptRole::Guest
    {
        let planned_tools = tools::planned_tool_ids(
            &preset,
            expose_workspace_root,
            #[cfg(feature = "mesh")]
            &connection.tools(),
        );
        let include_uri_resources =
            cfg!(feature = "tool-files") && tools::has_tool_pack(&preset, "files");
        match crate::context_discovery::build_workspace_system_prompt(
            &opts.workspace,
            opts.context_home_dir.as_deref(),
            opts.agent_dir(cfg),
            resolved.target.model_id(),
            &planned_tools,
            &system_instructions,
            role.prompt_role(),
            &cfg.restricted_paths,
            include_uri_resources,
        ) {
            Ok(discovered) => {
                context_notices.extend(discovered.warnings);
                #[cfg(feature = "tool-files")]
                if include_uri_resources {
                    context_uri_resolver =
                        Some(crate::context_discovery::build_context_uri_resolver(
                            discovered.skills,
                            discovered.rules,
                            discovered.restricted,
                        ));
                }
                discovered.combined_instructions
            }
            Err(error) => {
                context_notices.push(format!("Context discovery skipped: {error}"));
                system_instructions
            }
        }
    } else {
        system_instructions
    };

    let built_provider = providers::build_provider(
        resolved,
        epochs.clone(),
        session_store.clone(),
        session_id,
        &opts.data_dir,
        expose_workspace_root.then_some(opts.workspace.as_path()),
        Some(system_instructions.clone()),
        thinking_hook,
    )
    .await?;

    // 7. Assemble Slot 3 static + dynamic store tools.
    #[cfg(feature = "mesh")]
    connection.protect_secrets(&built_provider.redactor)?;
    #[cfg(feature = "tool-board")]
    let board_identity =
        role.board_identity(&opts.data_dir, &opts.workspace, session_id, &preset)?;
    #[cfg(all(feature = "middleware-core", feature = "tool-lsp"))]
    let lsp_writethrough_slot: Arc<
        std::sync::OnceLock<Arc<oms_middleware_core::LspWritethroughMiddleware>>,
    > = Arc::new(std::sync::OnceLock::new());
    let adapt = |tool: Arc<dyn Tool>| {
        #[cfg(feature = "tool-board")]
        let tool = match &board_identity {
            Some(identity) => tools::sign_board(tool, identity),
            None => tool,
        };
        #[cfg(all(feature = "middleware-core", feature = "tool-lsp"))]
        let tool = lsp_hook::PostEditWritethroughTool::wrap_if_edit_tool(
            tool,
            Arc::clone(&lsp_writethrough_slot),
        );
        #[cfg(feature = "mesh")]
        let tool = connection.adapt(tool);
        tool
    };

    let auth_domain = AuthorizationDomain::new(format!(
        "oms-next:session:{}:branch:{}",
        session_id.as_u64(),
        branch_id.as_u64()
    ))
    .map_err(|error| format!("invalid authorization domain: {error}"))?;

    let store_mgr = StoreManager::new(opts.data_dir.clone(), grant_store);
    let mut assembled = tools::assemble_tools(
        &preset,
        &opts.workspace,
        expose_workspace_root,
        &opts.data_dir,
        &session_store,
        session_id,
        &store_mgr,
        &context_scope,
        policy_epoch,
        &auth_domain,
        authority_layers.effective(),
        Arc::clone(&fs_broker),
        &epochs,
        &built_provider.redactor,
        #[cfg(all(feature = "context-discovery", feature = "tool-files"))]
        context_uri_resolver,
        &opts.explicit_store_modules,
        role.allow_store_modules(),
        #[cfg(feature = "mesh")]
        &connection.tools(),
        cfg,
        opts.approves_unseen(cfg),
        &adapt,
    )
    .await?;
    #[cfg(feature = "middleware-core")]
    let goal_controller = {
        let budget = oms_middleware_core::GoalBudgetConfig {
            max_wall_clock_ms: opts.goal_budget.max_wall_clock_ms,
            warn_cost_micros_usd: opts.goal_budget.warn_cost_micros_usd,
            max_cost_micros_usd: opts.goal_budget.max_cost_micros_usd,
            ..oms_middleware_core::GoalBudgetConfig::default()
        };
        match build_goal_tool(mode, opts.goal_override.as_deref(), budget)? {
            Some((controller, goal_tool)) => {
                if let Err(error) = assembled.registry.register_static(goal_tool) {
                    assembled
                        .skipped_notices
                        .push(format!("Skipped `goal` tool registration: {error}"));
                } else {
                    assembled.active_tool_ids.push("goal".to_owned());
                }
                Some(controller)
            }
            None => None,
        }
    };
    #[cfg(feature = "context-discovery")]
    assembled.skipped_notices.extend(context_notices);
    assembled.skipped_notices.extend(mesh_notices);
    assembled
        .skipped_notices
        .extend(unknown_denied_tools(cfg, &assembled.active_tool_ids));

    // 8. Build SessionCoordinatorConfig with approval policy.
    let mut coord_cfg = SessionCoordinatorConfig::new(
        engine_id,
        session_id,
        branch_id,
        &built_provider.spec.model_id,
    );
    coord_cfg.context_scope = context_scope;
    coord_cfg.authorization_domain = auth_domain;
    coord_cfg.system_instructions = system_instructions;
    coord_cfg.native_correlation_policy = built_provider.spec.kind.native_correlation_policy();
    coord_cfg.approval_policy = approval_policy(cfg, &opts.workspace, opts.approval_mode(cfg));
    #[cfg(feature = "mesh")]
    if let Some(steps) = connection.max_turn_steps() {
        coord_cfg.max_turn_steps = steps;
    }
    #[cfg(feature = "mesh")]
    let main_approvals = Arc::clone(&approval_channel);

    let effective_approval: Arc<dyn TrustedApprovalChannel> = if opts.auto_approve {
        Arc::new(AutoApproveTrustedChannel)
    } else {
        approval_channel
    };

    #[cfg(feature = "middleware-core")]
    let active_descriptors = assembled.registry.descriptors();

    #[cfg(all(feature = "middleware-core", feature = "tool-lsp"))]
    let lsp_writethrough = match assembled.processes.language_servers() {
        Some(lsp_tool) => {
            let (_, mw_identity) = core_middleware_identity()?;
            let mw = lsp_hook::build_lsp_writethrough_middleware(
                mw_identity,
                lsp_tool,
                Arc::clone(&fs_broker) as Arc<dyn oms_sdk::HostCapProxy>,
            );
            drop(lsp_writethrough_slot.set(Arc::clone(&mw)));
            Some(mw)
        }
        None => None,
    };
    #[cfg(all(feature = "middleware-core", feature = "tool-board"))]
    let board_guard = match assembled.board_store.clone() {
        Some(store) => {
            let (_, mw_identity) = core_middleware_identity()?;
            let handle = board_identity.as_ref().map(|id| id.name().to_owned());
            Some(board_hook::build_board_write_guard_middleware(
                mw_identity,
                store,
                handle,
            ))
        }
        None => None,
    };

    let mut compaction_policy = CompactionPolicyConfig::default();
    if built_provider.spec.context_window_tokens > 0 {
        compaction_policy.auto_enabled = true;
        compaction_policy.context_window_tokens = Some(built_provider.spec.context_window_tokens);
    }

    let mut builder =
        SessionCoordinator::builder(coord_cfg, session_store.clone(), built_provider.provider)
            .with_provider_capabilities(built_provider.capabilities)
            .with_epochs(epochs)
            .with_authority_layers(authority_layers)
            .with_tools(assembled.registry)
            .with_host_caps(fs_broker)
            .with_redactor(built_provider.redactor.clone())
            .with_approval_channel(effective_approval)
            .with_compaction_policy(compaction_policy)
            .map_err(|error| format!("invalid compaction policy: {error}"))?;

    if let Some(tx) = event_tx {
        builder = builder.with_event_sender(tx);
    }

    // 9. Wire Slot 2 Memory backend (`mnemopi`, `local`, or `off`), Slot 5 core middlewares
    //    (`ModeGateMiddleware`, `TtsrRuleEngine`, `PrewalkController`, `LspWritethroughMiddleware`,
    //    `BoardWriteGuardMiddleware`), and composite contribution blob loader.
    let memory = connect_memory(
        builder,
        opts.memory_override.unwrap_or(cfg.memory),
        &opts.data_dir,
    )?;
    assembled.skipped_notices.extend(memory.notice);
    let builder = memory.builder;

    #[cfg(feature = "middleware-core")]
    let connected_mw = connect_core_middlewares(
        builder,
        mode,
        &active_descriptors,
        &opts.data_dir,
        expose_workspace_root.then_some(opts.workspace.as_path()),
        &CompanionMiddlewares {
            #[cfg(feature = "tool-lsp")]
            lsp_writethrough: lsp_writethrough.clone(),
            #[cfg(feature = "tool-board")]
            board_guard: board_guard.clone(),
        },
        &mut assembled.skipped_notices,
    )?;
    #[cfg(feature = "middleware-core")]
    let builder = connected_mw.builder;
    #[cfg(not(feature = "middleware-core"))]
    if matches!(
        mode,
        ExecutionModeChoice::Goal | ExecutionModeChoice::Prewalk
    ) {
        assembled.skipped_notices.push(format!(
            "Mode `{}` requires `middleware-core` for full controller orchestration (read-only authority fallback applied).\n{}",
            mode.as_str(),
            crate::modules::format_enable_hint("middleware-core", None)
        ));
    }

    let composite_loader: Arc<dyn ContributionBlobLoader> =
        Arc::new(CompositeContributionBlobLoader {
            #[cfg(feature = "middleware-core")]
            mode_gate: Some(connected_mw.mode_gate),
            inner: memory.blob_loader,
            #[cfg(feature = "middleware-core")]
            middleware_blobs: MiddlewareBlobResolvers {
                ttsr_blobs: connected_mw.ttsr_blobs,
                prewalk: connected_mw.prewalk,
                #[cfg(feature = "tool-lsp")]
                lsp_writethrough,
                #[cfg(feature = "tool-board")]
                board_guard,
            },
            session_store,
            session_id,
        });
    let builder = builder.with_contribution_loader(composite_loader);

    // 10. Wire Slot 2 Companion Trajectory Observer (`observational` or `off`).
    let observer = connect_observer(
        builder,
        opts.observer_override.unwrap_or(cfg.observer),
        cfg,
        session_id,
    );
    assembled.skipped_notices.extend(observer.notice);
    let builder = observer.builder;

    #[cfg(feature = "mesh")]
    let builder = match connection.code_filter() {
        Some(filter) => builder.with_middleware(filter),
        None => builder,
    };

    // 12. Create or recover durable SessionCoordinator.
    let started = start_session(
        builder,
        session_id,
        should_recover,
        &built_provider.redactor,
    )
    .await;
    let coordinator = match started {
        Ok(coordinator) => coordinator,
        Err(error) => {
            if let Some(lease) = daemon_lease {
                lease.release().await;
            }
            observer.connection.shutdown().await;
            #[expect(
                clippy::let_underscore_must_use,
                reason = "best-effort cleanup; the session error below is the one to report"
            )]
            let _ = tokio::join!(
                assembled.host.shutdown_all(),
                assembled.processes.end_session(session_id)
            );
            return Err(error);
        }
    };

    #[cfg(feature = "mesh")]
    let known_notices = assembled.skipped_notices.clone();
    #[cfg(feature = "mesh")]
    let swarm = connection.join(
        || Agent {
            cfg: cfg.clone(),
            opts: RuntimeLaunchOptions {
                routing: routing.clone(),
                ..opts.clone()
            },
            authority: authority_layers,
            approvals: main_approvals,
            #[cfg(feature = "tool-board")]
            main_session: session_id.as_u64(),
            depth: 0,
            guest_of: None,
            known_notices,
        },
        &mut assembled.skipped_notices,
    );

    Ok(ActiveRuntimeStack {
        coordinator,
        tool_host: assembled.host,
        tool_processes: assembled.processes,
        observer: observer.connection,
        daemon_lease,
        provider_spec: built_provider.spec,
        routing,
        redactor: built_provider.redactor,
        active_tool_ids: assembled.active_tool_ids,
        skipped_notices: assembled.skipped_notices,
        memory_label: memory.label,
        observer_label: observer.label,
        mode,
        session_id,
        branch_id,
        data_dir: opts.data_dir.clone(),
        #[cfg(feature = "middleware-core")]
        ttsr_engine: connected_mw.ttsr_engine,
        #[cfg(feature = "middleware-core")]
        workspace_ttsr_engine: connected_mw.workspace_ttsr_engine,
        #[cfg(feature = "middleware-core")]
        goal_controller,
        #[cfg(feature = "mesh")]
        swarm,
    })
}
