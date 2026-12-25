//! Durable store initialization, session selection, system prompt rendering, and teardown
//! drain helpers for `runtime_stack`.

#![forbid(unsafe_code)]

#[cfg(any(
    feature = "frontend-acp",
    feature = "frontend-rpc",
    feature = "frontend-tui",
    feature = "mesh"
))]
use std::time::Duration;

#[cfg(any(
    feature = "frontend-acp",
    feature = "frontend-rpc",
    feature = "frontend-tui",
    feature = "mesh"
))]
use oms_contracts::EngineEvent;
use oms_contracts::{BranchId, LeaseEpoch, PolicyEpoch, ResourceHandleId, SessionId};
use oms_runtime::{RuntimeError, SessionCoordinator, SessionCoordinatorBuilder};
use oms_sdk::SessionStore;
use oms_security_runtime::{LiveEpochFence, LiveEpochs, StreamingLiteralRedactor};
use oms_storage_sqlite::SqliteSessionStore;
use oms_store::HostGrantStore;
#[cfg(any(
    feature = "frontend-acp",
    feature = "frontend-rpc",
    feature = "frontend-tui",
    feature = "mesh"
))]
use tokio::sync::broadcast;

use super::{RuntimeLaunchOptions, StackError};
use crate::config::{ExecutionModeChoice, OmsResult};

/// Wait up to `limit` for every remaining clone of the coordinator's event sender to drop.
///
/// Background storage tasks spawned by `SessionCoordinator` (resumed-session blob collection and
/// the retention worker) hold a clone of `event_tx` alongside their cloned `SqliteSessionStore`
/// and `MemorySystem` handles, dropping those handles as they exit. Waiting for channel closure
/// deterministically releases open SQLite file handles before teardown returns (critical on
/// Windows/NTFS).
#[cfg(any(
    feature = "frontend-acp",
    feature = "frontend-rpc",
    feature = "frontend-tui",
    feature = "mesh"
))]
pub(super) async fn wait_for_background_storage(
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
pub(super) struct OpenStores {
    pub(super) sessions: SqliteSessionStore,
    pub(super) grants: HostGrantStore,
    pub(super) policy_epoch: PolicyEpoch,
    pub(super) epochs: LiveEpochFence,
}

/// Open the `SQLite` WAL session store and the context-bound host grant store.
pub(super) fn open_stores(
    opts: &RuntimeLaunchOptions,
    expose_workspace_root: bool,
) -> OmsResult<OpenStores> {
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
pub(super) async fn choose_session(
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

pub(super) fn render_system_instructions(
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
        ExecutionModeChoice::Goal => {
            " Execution mode is GOAL (autonomous goal-driven execution within configured budgets)."
        }
        ExecutionModeChoice::Prewalk => {
            " Execution mode is PREWALK (read-only planning pass before approved execution handoff)."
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
pub(super) async fn start_session(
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
