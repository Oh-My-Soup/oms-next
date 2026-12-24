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
mod launch_options;
mod memory;
#[cfg(feature = "middleware-core")]
mod mode_gate;
mod observer;
mod role;
#[cfg(feature = "mesh")]
mod swarm_connection;

use std::{path::PathBuf, sync::Arc, time::Duration};

use oms_contracts::{
    AuthorizationDomain, BranchId, EngineEvent, LeaseEpoch, PolicyEpoch, ResourceHandleId,
    SessionId,
};
use oms_platform_user::private::create_dir_all;
use oms_runtime::{
    AutoApproveTrustedChannel, ContributionBlobLoader, RuntimeError, SessionCoordinator,
    SessionCoordinatorBuilder, SessionCoordinatorConfig, ToolHost, TurnSummary,
};
use oms_sdk::{CancelSignal, SessionStore, Tool, TrustedApprovalChannel};
use oms_security_runtime::{
    BrokeredRoot, ConfinedFsCapBroker, DEFAULT_MAX_WRITE_BYTES, LiveEpochFence, LiveEpochs,
    StreamingLiteralRedactor,
};
use oms_storage_sqlite::SqliteSessionStore;
use oms_store::{HostGrantStore, StoreManager};
use tokio::sync::broadcast;

pub use self::launch_options::RuntimeLaunchOptions;
#[cfg(feature = "middleware-core")]
use self::mode_gate::connect_mode_gate;
#[cfg(feature = "mesh")]
pub(crate) use self::{approval_rules::is_denied_tool, swarm_connection::SubagentSession};
use self::{
    approval_rules::{approval_policy, unknown_denied_tools},
    memory::{CompositeContributionBlobLoader, connect_memory},
    observer::{ObserverConnection, connect_observer},
};
pub(crate) use self::{
    observer::{ObserverLossReport, is_wss_url, last_observer_losses, resolve_observer_ws_url},
    role::{Client, MeshKeeper, StackRole},
};
#[cfg(feature = "mesh")]
use crate::mesh_host::{Agent, MainMember};
use crate::{
    config::{self, ExecutionModeChoice, OmsNextConfig, OmsResult},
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
    #[cfg(any(feature = "frontend-acp", feature = "frontend-tui", feature = "mesh"))]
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
    pub provider_spec: ResolvedProviderSpec,
    /// For the options of the next runtime of this session, so that it runs on the same target.
    #[cfg_attr(
        not(any(feature = "frontend-acp", feature = "frontend-tui")),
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
    #[cfg(any(feature = "frontend-acp", feature = "frontend-tui"))]
    pub(crate) async fn close(self) -> ShutdownReport {
        let mut report = ShutdownReport::default();
        Box::pin(self.close_with_report(&mut report)).await;
        report
    }

    /// Like [`Self::close`], filling `report` step by step before dropping the coordinator and
    /// waiting for background storage tasks to release their SQLite handles.
    #[cfg(any(feature = "frontend-acp", feature = "frontend-tui", feature = "mesh"))]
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
    }
}

/// Wait up to `limit` for every remaining clone of the coordinator's event sender to drop.
///
/// Background storage tasks spawned by `SessionCoordinator` (resumed-session blob collection and
/// the retention worker) hold a clone of `event_tx` alongside their cloned `SqliteSessionStore`
/// and `MemorySystem` handles, dropping those handles as they exit. Waiting for channel closure
/// deterministically releases open SQLite file handles before teardown returns (critical on
/// Windows/NTFS).
#[cfg(any(feature = "frontend-acp", feature = "frontend-tui", feature = "mesh"))]
async fn wait_for_background_storage(
    mut events: broadcast::Receiver<EngineEvent>,
    limit: Duration,
) {
    let drain = async {
        while let Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) = events.recv().await {}
    };
    #[expect(
        clippy::let_underscore_must_use,
        reason = "teardown wait is bounded; if a task stalls past the limit teardown still completes"
    )]
    let _ = tokio::time::timeout(limit, drain).await;
}

/// Allocate a fresh unused numeric [`SessionId`] strictly greater than all existing sessions
/// in `store`.
pub(crate) fn allocate_next_session_id(store: &SqliteSessionStore) -> OmsResult<SessionId> {
    const PAGE_SIZE: usize = 10_000;
    let mut offset = 0usize;
    let mut max_id = 0u64;
    loop {
        let page = store
            .list_sessions(PAGE_SIZE, offset)
            .map_err(|error| format!("failed listing sessions to allocate ID: {error}"))?;
        let page_len = page.len();
        if let Some(last) = page.last() {
            max_id = max_id.max(last.session_id.as_u64());
        }
        if page_len < PAGE_SIZE {
            break;
        }
        offset = offset.saturating_add(page_len);
    }
    let next = max_id
        .checked_add(1)
        .ok_or_else(|| "exhausted numeric session IDs".to_owned())?;
    Ok(SessionId::new(next))
}

/// Scrub `text` through `redactor`, replacing any registered secret literals with `[REDACTED]`.
pub(crate) fn scrub_with_redactor(redactor: &StreamingLiteralRedactor, text: &str) -> String {
    String::from_utf8_lossy(&redactor.redact_bytes(text.as_bytes())).into_owned()
}

/// The name under which file tools know the workspace.
pub(crate) fn workspace_handle() -> OmsResult<ResourceHandleId> {
    ResourceHandleId::new("workspace").map_err(|error| format!("invalid workspace handle: {error}"))
}

/// The durable stores of a data directory and the epochs they start with.
struct OpenStores {
    sessions: SqliteSessionStore,
    grants: HostGrantStore,
    policy_epoch: PolicyEpoch,
    epochs: LiveEpochFence,
}

/// Open the `SQLite` WAL session store and the context-bound host grant store.
fn open_stores(opts: &RuntimeLaunchOptions, expose_workspace_root: bool) -> OmsResult<OpenStores> {
    let session_store = SqliteSessionStore::open(opts.data_dir.join("sessions.sqlite"))
        .map_err(|error| format!("failed to open sessions.sqlite: {error}"))?;
    let grant_store = HostGrantStore::open_for_data_dir(&opts.data_dir)
        .map_err(|error| format!("failed to open grants.sqlite: {error}"))?;
    if expose_workspace_root {
        grant_store
            .assert_outside_project(&opts.workspace)
            .map_err(|error| format!("unsafe grant store inside workspace: {error}"))?;
    }

    let policy_epoch = grant_store
        .current_policy_epoch()
        .map_err(|error| format!("failed reading current policy_epoch: {error}"))?;
    let capability_epoch = grant_store
        .current_capability_epoch()
        .map_err(|error| format!("failed reading current capability_epoch: {error}"))?;
    let epochs = LiveEpochFence::new(LiveEpochs::new(
        LeaseEpoch::initial(),
        policy_epoch,
        capability_epoch,
    ));
    Ok(OpenStores {
        sessions: session_store,
        grants: grant_store,
        policy_epoch,
        epochs,
    })
}

/// Choose the durable `(session_id, branch_id)`, and whether that session already exists.
async fn choose_session(
    session_store: &SqliteSessionStore,
    opts: &RuntimeLaunchOptions,
) -> Result<(SessionId, BranchId, bool), StackError> {
    if let Some(explicit_id) = opts.session_id {
        let sid = SessionId::new(explicit_id);
        let existing_header = session_store
            .load_header(sid)
            .await
            .map_err(|error| format!("failed checking session {explicit_id}: {error}"))?;
        if let Some(header) = existing_header {
            let bid = opts
                .branch_id
                .map_or(header.active_branch_id, BranchId::new);
            // The store returns an empty transcript for a branch that does not exist, and the
            // session would go on without its history.
            if opts.require_existing_session && bid != header.active_branch_id {
                let transcript = session_store
                    .load_transcript(sid, bid)
                    .await
                    .map_err(|error| format!("failed checking branch {bid}: {error}"))?;
                if transcript.is_empty() {
                    return Err(StackError::BranchNotFound(format!(
                        "session {explicit_id} has no branch {bid}"
                    )));
                }
            }
            Ok((sid, bid, true))
        } else {
            if opts.require_existing_session {
                return Err(StackError::SessionNotFound(format!(
                    "session not found: {explicit_id}"
                )));
            }
            let bid = opts.branch_id.map_or_else(BranchId::initial, BranchId::new);
            Ok((sid, bid, false))
        }
    } else {
        let sid = allocate_next_session_id(session_store)?;
        let bid = opts.branch_id.map_or_else(BranchId::initial, BranchId::new);
        Ok((sid, bid, false))
    }
}

fn render_system_instructions(
    mode: ExecutionModeChoice,
    goal: Option<&str>,
    ws_handle: &ResourceHandleId,
    expose_workspace_root: bool,
) -> String {
    let mode_clause = match mode {
        ExecutionModeChoice::Normal => "",
        ExecutionModeChoice::Plan => {
            " Execution mode is PLAN (read-only analysis; do not attempt mutating writes or shell execution)."
        }
        ExecutionModeChoice::Explore => {
            " Execution mode is EXPLORE (read-only reconnaissance; inspect before mutating)."
        }
    };
    let goal_clause = goal
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map_or_default(|goal| format!("\nActive session goal: {goal}"));
    if expose_workspace_root {
        format!(
            "You are OMS v2 (oms-next), a formally verified modular Rust coding assistant. Authorized workspace filesystem root_handle is \"{}\"; pass root_handle: \"{}\" when invoking filesystem tools such as read_file, list_dir, or edit.{mode_clause}{goal_clause}",
            ws_handle.as_str(),
            ws_handle.as_str()
        )
    } else {
        format!(
            "You are OMS v2 (oms-next), a formally verified modular Rust coding assistant. Direct filesystem tool roots are disabled while launched from $HOME to protect local OMS credentials and grant stores; launch `oms-next` inside a project directory to enable workspace file tools.{mode_clause}{goal_clause}"
        )
    }
}

/// Create or recover the durable session. The error text contains no secrets.
async fn start_session(
    builder: SessionCoordinatorBuilder,
    session_id: SessionId,
    should_recover: bool,
    redactor: &StreamingLiteralRedactor,
) -> Result<SessionCoordinator, StackError> {
    let (action, started) = if should_recover {
        let recovered = builder.recover_session(true).await;
        (
            "recover",
            recovered.map(|(coordinator, _report)| coordinator),
        )
    } else {
        ("create", builder.create_session().await)
    };
    started.map_err(|error| {
        let message = format!(
            "failed to {action} session {}: {}",
            session_id.as_u64(),
            scrub_with_redactor(redactor, &error.to_string())
        );
        match error {
            RuntimeError::SessionNotFound(_) => StackError::SessionNotFound(message),
            RuntimeError::FenceConflict(_) if !should_recover => {
                StackError::SessionIdTaken(message)
            }
            _ => StackError::Other(message),
        }
    })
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
    let authority_layers = match mode {
        ExecutionModeChoice::Plan | ExecutionModeChoice::Explore => {
            tools::readonly_fs_authority_layers(expose_workspace_root)
        }
        ExecutionModeChoice::Normal => {
            tools::build_authority_layers(&ws_handle, &preset, expose_workspace_root)
        }
    };
    #[cfg(feature = "mesh")]
    let authority_layers = role.authority(authority_layers, &preset);
    let allow_broker_write = expose_workspace_root
        && mode == ExecutionModeChoice::Normal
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

    // 4. Allocate or resume durable `(session_id, branch_id)`.
    let (session_id, branch_id, should_recover) = choose_session(&session_store, opts).await?;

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

    let built_provider = providers::build_provider(
        resolved,
        epochs.clone(),
        session_store.clone(),
        session_id,
        &opts.data_dir,
        &opts.workspace,
        Some(system_instructions.clone()),
        thinking_hook,
    )?;

    // 7. Assemble Slot 3 static + dynamic store tools.
    #[cfg(feature = "mesh")]
    connection.protect_secrets(&built_provider.redactor)?;
    #[cfg(feature = "tool-board")]
    let board_identity =
        role.board_identity(&opts.data_dir, &opts.workspace, session_id, &preset)?;
    let adapt = |tool: Arc<dyn Tool>| {
        #[cfg(feature = "tool-board")]
        let tool = match &board_identity {
            Some(identity) => tools::sign_board(tool, identity),
            None => tool,
        };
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
        &store_mgr,
        &context_scope,
        policy_epoch,
        &auth_domain,
        Arc::clone(&fs_broker),
        &epochs,
        &built_provider.redactor,
        &opts.explicit_store_modules,
        role.allow_store_modules(),
        #[cfg(feature = "mesh")]
        &connection.tools(),
        cfg,
        opts.approves_unseen(cfg),
        &adapt,
    )
    .await?;
    assembled.skipped_notices.extend(mesh_notices);
    assembled
        .skipped_notices
        .extend(unknown_denied_tools(cfg, &assembled.active_tool_ids));

    // 7b. When `context-discovery` is compiled and workspace access is enabled, enrich the
    //     system instructions with VCS-bounded project context (`AGENTS.md`), skills, and rules.
    #[cfg(feature = "context-discovery")]
    let system_instructions = if expose_workspace_root {
        match crate::context_discovery::build_workspace_system_prompt(
            &opts.workspace,
            opts.agent_dir(cfg),
            &built_provider.spec.model_id,
            &assembled.active_tool_ids,
            &system_instructions,
            role.is_subagent(),
        ) {
            Ok(discovered) => {
                assembled.skipped_notices.extend(discovered.warnings);
                discovered.combined_instructions
            }
            Err(error) => {
                assembled
                    .skipped_notices
                    .push(format!("Context discovery skipped: {error}"));
                system_instructions
            }
        }
    } else {
        system_instructions
    };

    // 8. Build SessionCoordinatorConfig with approval policy.
    let engine_id = session_store
        .allocate_engine_id()
        .map_err(|error| format!("failed allocating an engine ID: {error}"))?;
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

    let mut builder =
        SessionCoordinator::builder(coord_cfg, session_store.clone(), built_provider.provider)
            .with_provider_capabilities(built_provider.capabilities)
            .with_epochs(epochs)
            .with_authority_layers(authority_layers)
            .with_tools(assembled.registry)
            .with_host_caps(fs_broker)
            .with_redactor(built_provider.redactor.clone())
            .with_approval_channel(effective_approval);

    if let Some(tx) = event_tx {
        builder = builder.with_event_sender(tx);
    }

    // 9. Wire Slot 2 Memory backend (`mnemopi`, `local`, or `off`) + composite blob loader.
    let memory = connect_memory(
        builder,
        opts.memory_override.unwrap_or(cfg.memory),
        &opts.data_dir,
    )?;
    assembled.skipped_notices.extend(memory.notice);
    let composite_loader: Arc<dyn ContributionBlobLoader> =
        Arc::new(CompositeContributionBlobLoader {
            inner: memory.blob_loader,
            session_store,
            session_id,
        });
    let builder = memory.builder.with_contribution_loader(composite_loader);

    // 10. Wire Slot 2 Companion Trajectory Observer (`observational` or `off`).
    let observer = connect_observer(
        builder,
        opts.observer_override.unwrap_or(cfg.observer),
        cfg,
        session_id,
    );
    assembled.skipped_notices.extend(observer.notice);
    let builder = observer.builder;

    // 11. Wire Slot 5 ModeGateMiddleware when `middleware-core` is compiled.
    #[cfg(feature = "middleware-core")]
    let builder = connect_mode_gate(builder, mode, &active_descriptors)?;
    #[cfg(not(feature = "middleware-core"))]
    if mode != ExecutionModeChoice::Normal {
        assembled.skipped_notices.push(format!(
            "Mode `{}` enforced via read-only authority layers (enable `middleware-core` for full ModeGateMiddleware).\n{}",
            mode.as_str(),
            crate::modules::format_enable_hint("middleware-core", None)
        ));
    }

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
        #[cfg(feature = "mesh")]
        swarm,
    })
}

#[cfg(all(
    feature = "frontend-tui",
    feature = "observer-observational",
    feature = "provider-ollama"
))]
#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::{
        config::{MemoryBackendChoice, ObserverChoice, ToolPackPreset},
        mesh_options::MeshOptions,
    };

    async fn build(cfg: &OmsNextConfig, opts: &RuntimeLaunchOptions) -> ActiveRuntimeStack {
        let keeper = MeshKeeper::default();
        let role = StackRole::Main(&keeper, Client::SingleTurn);
        let approvals = Arc::new(AutoApproveTrustedChannel);
        build_runtime_stack(cfg, opts, approvals, None, None, role)
            .await
            .unwrap()
    }

    fn observed_session(
        name: &str,
        observer_ws_url: &str,
    ) -> (PathBuf, OmsNextConfig, RuntimeLaunchOptions) {
        let dir = std::env::temp_dir().join(format!("oms-next-{name}-{}", std::process::id()));
        let workspace = dir.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let cfg = OmsNextConfig {
            observer_ws_url: Some(observer_ws_url.to_owned()),
            ..OmsNextConfig::default()
        };
        let opts = RuntimeLaunchOptions {
            workspace,
            data_dir: dir.join("data"),
            explicit_data_dir: true,
            session_id: None,
            branch_id: None,
            require_existing_session: false,
            provider_override: Some("ollama".to_owned()),
            model_override: Some("test-model".to_owned()),
            endpoint_override: Some("http://127.0.0.1:1".to_owned()),
            thinking_effort_override: None,
            routing: Routing::default(),
            tools_override: Some(ToolPackPreset::None),
            memory_override: Some(MemoryBackendChoice::Off),
            observer_override: Some(ObserverChoice::Observational),
            mode_override: None,
            goal_override: None,
            auto_approve: false,
            approval_mode_override: None,
            explicit_store_modules: Vec::new(),
            oms_agent_dir: None,
            mesh: MeshOptions::default(),
        };
        (dir, cfg, opts)
    }

    #[tokio::test]
    async fn observer_losses_are_reported_if_another_step_fails() {
        let (dir, cfg, opts) = observed_session("shutdown", "ws://127.0.0.1:1");
        let mut stack = build(&cfg, &opts).await;
        stack.coordinator.run_turn("hello").await.unwrap_err();
        // The report cannot be saved below a file.
        let file = dir.join("file");
        fs::write(&file, "").unwrap();
        stack.data_dir = file.join("data");

        let notices = stack.close().await.notices();
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(notices[0].contains("failed saving"), "{notices:?}");
        assert!(notices[1].contains("not acknowledged"), "{notices:?}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn observer_losses_are_known_before_the_tools_are_stopped() {
        use std::{
            future::{Future as _, poll_fn},
            pin::pin,
            task::Poll,
        };

        let (dir, cfg, opts) = observed_session("partial", "ws://127.0.0.1:1");
        let mut stack = build(&cfg, &opts).await;
        stack.coordinator.run_turn("hello").await.unwrap_err();

        // The report is saved right after the flush. Stop waiting as soon as the file exists, which
        // is what the limit does if a tool does not end.
        let saved = stack.data_dir.join("observer-losses.json");
        let mut report = ShutdownReport::default();
        {
            let mut shutdown = pin!(stack.shut_down(&mut report));
            poll_fn(|cx| {
                let ended = shutdown.as_mut().poll(cx).is_ready();
                if ended || saved.exists() {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            })
            .await;
        }
        assert!(report.observer_losses.is_some());
        // Windows cannot delete files that are open.
        drop(stack);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn wss_observer_address_leaves_the_observer_off_with_a_notice() {
        let (dir, cfg, opts) = observed_session("wss", "wss://127.0.0.1:1");
        let stack = build(&cfg, &opts).await;

        assert_eq!(stack.observer_label, "off (wss:// not supported)");
        assert!(stack.observer_losses().is_none());
        assert!(
            stack
                .skipped_notices
                .iter()
                .any(|notice| notice.contains("`wss://`") && notice.contains("`ws://`")),
            "{:?}",
            stack.skipped_notices
        );
        assert_eq!(stack.close().await.errors, [] as [String; 0]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn closing_a_runtime_stack_waits_for_background_storage_senders_to_drop() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (dir, cfg, mut opts) = observed_session("bg-close", "ws://127.0.0.1:1");
        opts.observer_override = Some(ObserverChoice::Off);

        let (event_tx, _event_rx) = broadcast::channel::<EngineEvent>(16);
        let bg_tx = event_tx.clone();
        let keeper = MeshKeeper::default();
        let role = StackRole::Main(&keeper, Client::SingleTurn);
        let approvals = Arc::new(AutoApproveTrustedChannel);
        let stack = build_runtime_stack(&cfg, &opts, approvals, Some(event_tx), None, role)
            .await
            .unwrap();

        // Simulate a detached `collect_session_blobs` blocking task still holding a cloned
        // `SqliteSessionStore` and `event_tx` when shutdown runs.
        let bg_store = stack.coordinator.store().clone();
        let released = Arc::new(AtomicBool::new(false));
        let released_bg = Arc::clone(&released);
        let bg = tokio::task::spawn_blocking(move || {
            std::thread::sleep(Duration::from_millis(80));
            drop(bg_store);
            released_bg.store(true, Ordering::Release);
            drop(bg_tx);
        });

        assert_eq!(stack.close().await.errors, [] as [String; 0]);
        assert!(
            released.load(Ordering::Acquire),
            "teardown returned before background storage task released its SQLite handle"
        );
        bg.await.unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }
}
