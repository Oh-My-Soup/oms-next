//! Slash commands that open, name, copy and describe sessions.

use oms_contracts::{BranchId, EngineId, LeaseEpoch, SessionHeader, SessionId, StorageFence};
use oms_frontend_tui::InteractiveRuntimeUpdate;
use oms_sdk::SdkError;
use oms_storage_sqlite::SqliteSessionStore;
use tokio::sync::watch;

use super::{
    TuiWorkerState,
    commands::scrub,
    session_list::{branch_lines, list_sessions, session_lines, tree_lines},
    stack_switch::SessionTarget,
    startup::{Opening, open_session},
    ui::counted,
};
use crate::{
    config::OmsResult,
    runtime_stack::{allocate_next_session_id, scrub_with_redactor},
    session_resume::{
        FROM_ELSEWHERE, existing_session, is_from_elsewhere, latest_session, open_session_store,
        workspace_scope,
    },
};

/// Longest title of a session, in characters.
const MAX_TITLE_CHARS: usize = 120;
/// How often a fork picks another ID after another program took the one that was free.
const FORK_ID_ATTEMPTS: u32 = 16;

const NO_SESSION: &str = "No session is open yet. Write a prompt, or see `/resume`.";
const UNFINISHED_WORK: &str = "the last turn was cut off, and a copy would not know what became of its calls. Start a model first, for example with `/provider <name>`. It saves what is known, and then you can copy.";

/// The store and the ID of the session and branch that a command is about.
struct OpenSession {
    store: SqliteSessionStore,
    session_id: SessionId,
    branch_id: BranchId,
}

impl OpenSession {
    fn find(state: &TuiWorkerState) -> OmsResult<Option<Self>> {
        let Some((session_id, branch_id)) = state.open_session() else {
            return Ok(None);
        };
        Ok(open_session_store(&state.opts.data_dir)?.map(|store| Self {
            store,
            session_id,
            branch_id,
        }))
    }

    /// Check that every call of the branch has an outcome. The store refuses to copy it otherwise,
    /// but only after [`Self::change`] has ended the lease of another program.
    fn check_can_be_copied(&self) -> OmsResult<()> {
        let dispatches = self.store.load_pending_dispatches(self.session_id);
        let outcomes = self.store.load_pending_provider_outcomes(self.session_id);
        let has_open_work = dispatches
            .map_err(|error| error.to_string())?
            .iter()
            .chain(&outcomes.map_err(|error| error.to_string())?)
            .any(|entry| entry.branch_id == self.branch_id);
        if has_open_work {
            return Err(UNFINISHED_WORK.to_owned());
        }
        Ok(())
    }

    /// Change the stored session while no runtime writes to it. A program that has it open must
    /// resume it afterwards.
    fn change<T>(
        &self,
        change: impl FnOnce(&SqliteSessionStore, &StorageFence) -> Result<T, SdkError>,
    ) -> Result<T, SdkError> {
        let writer_id: EngineId = self.store.allocate_engine_id()?;
        let current = self
            .store
            .load_session_summary(self.session_id)?
            .map_or_else(LeaseEpoch::initial, |summary| summary.header.lease_epoch);
        let header =
            self.store
                .replace_lease(self.session_id, writer_id, current.checked_next()?)?;
        change(
            &self.store,
            &StorageFence {
                session_id: self.session_id,
                branch_id: self.branch_id,
                writer_id,
                expected_lease_epoch: header.lease_epoch,
                expected_rev: header.revision,
            },
        )
    }
}

pub(super) async fn handle_resume_command(
    state: &mut TuiWorkerState,
    arg: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    const CODE: &str = "RESUME";
    if arg.is_empty() {
        send_session_list(state).await;
        return false;
    }
    state.missed_session = true;
    let session = match find_session(state, arg) {
        Ok(session) => session,
        Err(problem) => {
            state.ui.warning(CODE, problem).await;
            return false;
        }
    };
    // Without a model, this tries again to start one.
    if state.is_open(&session) && (state.active.is_some() || state.offline) {
        state.missed_session = false;
        let text = format!("Session {} is open already.", state.session_name());
        state.ui.info(CODE, text).await;
        return false;
    }

    let is_from_elsewhere =
        workspace_scope(&state.opts).is_ok_and(|here| is_from_elsewhere(&session, &here));
    let target = SessionTarget::Existing {
        session_id: session.session_id,
        branch_id: session.active_branch_id,
    };
    let opening = open_session(state, target, CODE, shutdown_rx).await;
    announce_session(state, opening).await;
    match opening {
        Opening::Running | Opening::HistoryOnly => {
            if is_from_elsewhere {
                state.ui.warning(CODE, FROM_ELSEWHERE).await;
            }
            false
        }
        Opening::Failed => false,
        Opening::ShuttingDown => true,
    }
}

/// Tell the user which stored session is open now.
pub(super) async fn announce_session(state: &TuiWorkerState, opening: Opening) {
    const CODE: &str = "RESUME";
    match opening {
        Opening::Running => {
            let messages = state
                .active
                .as_ref()
                .map_or(0, |live| live.stack.coordinator.transcript().len());
            let text = format!(
                "Resumed session {} with {}.",
                state.session_name(),
                counted(messages as u64, "message")
            );
            state.ui.success(CODE, text).await;
        }
        Opening::HistoryOnly => {
            let text = format!(
                "This is session {}. The agent can go on with it once a model runs.",
                state.session_name()
            );
            state.ui.info(CODE, text).await;
        }
        Opening::Failed | Opening::ShuttingDown => {}
    }
}

/// The session that the user names: by its number, or as the last one besides the open one.
fn find_session(state: &TuiWorkerState, arg: &str) -> OmsResult<SessionHeader> {
    let data_dir = &state.opts.data_dir;
    let store = open_session_store(data_dir)?;
    if arg.eq_ignore_ascii_case("last") {
        let open = state.open_session().map(|(session_id, _)| session_id);
        let latest = match &store {
            Some(store) => latest_session(store, data_dir, &workspace_scope(&state.opts)?, open)?,
            None => None,
        };
        return latest.ok_or_else(|| "There is no other saved session.".to_owned());
    }
    let session_id = parse_number(arg).map(SessionId::new).ok_or_else(|| {
        format!("`{arg}` is no session. Use `/resume`, `/resume <number>` or `/resume last`.")
    })?;
    match &store {
        Some(store) => existing_session(store, session_id),
        None => Err("No session was saved yet.".to_owned()),
    }
}

/// A session or branch number, with or without the `#` that the lists show.
fn parse_number(text: &str) -> Option<u64> {
    let digits = text.strip_prefix('#').unwrap_or(text);
    // `parse` alone also accepts a sign.
    digits
        .parse()
        .ok()
        .filter(|number| *number > 0 && digits.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Send the sessions for the picker of the interface. Returns how many there are, or `None` if
/// they could not be read, which the user is told.
pub(super) async fn send_session_list(state: &TuiWorkerState) -> Option<usize> {
    match list_sessions(state).await {
        Ok((sessions, has_more)) => {
            let count = sessions.len();
            state
                .ui
                .send(InteractiveRuntimeUpdate::Sessions { sessions, has_more })
                .await;
            Some(count)
        }
        Err(problem) => {
            // The picker would say forever that it is loading.
            state
                .ui
                .send(InteractiveRuntimeUpdate::Sessions {
                    sessions: Vec::new(),
                    has_more: false,
                })
                .await;
            state.ui.error("RESUME", problem).await;
            None
        }
    }
}

pub(super) async fn handle_new_command(
    state: &mut TuiWorkerState,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    const CODE: &str = "NEW";
    let before = state
        .open_session()
        .map(|_| format!(" The one before is {}.", state.session_name()));
    let is_unused = state
        .active
        .as_ref()
        .is_some_and(|live| live.stack.coordinator.transcript().is_empty());
    if is_unused {
        state.ui.info(CODE, "This session is new already.").await;
        return false;
    }
    match open_session(state, SessionTarget::New, CODE, shutdown_rx).await {
        Opening::Running => {
            let text = format!(
                "Started session {}.{}",
                state.session_name(),
                before.unwrap_or_default()
            );
            state.ui.success(CODE, text).await;
        }
        Opening::HistoryOnly => {
            state
                .ui
                .info(CODE, "The next model starts a new session.")
                .await;
        }
        Opening::Failed => {}
        Opening::ShuttingDown => return true,
    }
    false
}

pub(super) async fn handle_rename_command(state: &mut TuiWorkerState, arg: &str) {
    const CODE: &str = "RENAME";
    let title = arg.split_whitespace().collect::<Vec<_>>().join(" ");
    if title.is_empty() {
        state
            .ui
            .warning(CODE, "What is the new name? `/rename <title>` sets it.")
            .await;
        return;
    }
    if title.chars().count() > MAX_TITLE_CHARS {
        let text = format!("A title has at most {MAX_TITLE_CHARS} characters.");
        state.ui.warning(CODE, text).await;
        return;
    }

    let renamed = if let Some(live) = state.active.as_mut() {
        live.stack
            .coordinator
            .set_title(&title)
            .await
            .map_err(|error| scrub(live, &error))
    } else {
        match OpenSession::find(state) {
            Ok(Some(open)) => open
                .change(|store, fence| store.update_title(fence, title.as_str()))
                .map(|_| title)
                .map_err(|error| error.to_string()),
            Ok(None) => {
                state.ui.warning(CODE, NO_SESSION).await;
                return;
            }
            Err(problem) => Err(problem),
        }
    };
    match renamed {
        Ok(_) => {
            let text = format!("This is now session {}.", state.session_name());
            state.ui.success(CODE, text).await;
        }
        Err(problem) => {
            let text = format!("The session was not renamed: {problem}");
            state.ui.error(CODE, text).await;
        }
    }
}

pub(super) async fn handle_branch_command(
    state: &mut TuiWorkerState,
    arg: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    const CODE: &str = "BRANCH";
    state.missed_session = !arg.is_empty();
    let open = match OpenSession::find(state) {
        Ok(Some(open)) => open,
        Ok(None) => {
            state.ui.warning(CODE, NO_SESSION).await;
            return false;
        }
        Err(problem) => {
            state.ui.error(CODE, problem).await;
            return false;
        }
    };
    let branches = match open.store.list_branches(open.session_id) {
        Ok(branches) => branches,
        Err(error) => {
            let text = format!("The branches were not read: {error}");
            state.ui.error(CODE, text).await;
            return false;
        }
    };
    if arg.is_empty() {
        let mut lines = vec![format!("Branches of session {}", state.session_name())];
        lines.extend(branch_lines(&branches, open.branch_id));
        lines.push(
            "`/branch <number>` opens one, and `/branch new` copies the open one.".to_owned(),
        );
        state.ui.info(CODE, state.redact(&lines.join("\n"))).await;
        return false;
    }

    let is_new = arg.eq_ignore_ascii_case("new");
    let branch_id = if is_new {
        let is_empty = branches
            .iter()
            .all(|branch| branch.branch_id != open.branch_id || branch.message_count == 0);
        if is_empty {
            state.ui.warning(CODE, NOTHING_TO_COPY).await;
            return false;
        }
        match create_branch(state, &open).await {
            Ok(branch_id) => branch_id,
            Err(problem) => {
                let text = format!("The branch was not made: {problem}");
                state.ui.error(CODE, text).await;
                return false;
            }
        }
    } else {
        let wanted = parse_number(arg).map(BranchId::new);
        let Some(branch) = branches
            .iter()
            .find(|branch| Some(branch.branch_id) == wanted)
        else {
            let text = format!("This session has no branch `{arg}`. `/branch` lists them.");
            state.ui.warning(CODE, text).await;
            return false;
        };
        if branch.branch_id == open.branch_id {
            state.missed_session = false;
            state.ui.info(CODE, "This branch is open already.").await;
            return false;
        }
        branch.branch_id
    };

    let target = SessionTarget::Existing {
        session_id: open.session_id,
        branch_id,
    };
    let opening = open_session(state, target, CODE, shutdown_rx).await;
    match opening {
        Opening::Running | Opening::HistoryOnly => {}
        Opening::Failed => {
            if is_new {
                let text = format!(
                    "The new branch was saved. `/branch {}` opens it.",
                    branch_id.as_u64()
                );
                state.ui.info(CODE, text).await;
            }
            return false;
        }
        Opening::ShuttingDown => return true,
    }
    let text = format!(
        "Branch {} is open now. Branch {} stays as it was.",
        branch_id.as_u64(),
        open.branch_id.as_u64()
    );
    state.ui.success(CODE, text).await;
    if let Err(problem) = activate_open_branch(state).await {
        let text = format!("The next resume opens the other branch again: {problem}");
        state.ui.warning(CODE, text).await;
    }
    false
}

const NOTHING_TO_COPY: &str = "There is nothing to copy yet: this conversation has no messages.";

async fn create_branch(state: &mut TuiWorkerState, open: &OpenSession) -> OmsResult<BranchId> {
    if let Some(live) = state.active.as_mut() {
        return live
            .stack
            .coordinator
            .create_branch()
            .await
            .map_err(|error| scrub(live, &error));
    }
    open.check_can_be_copied()?;
    open.change(SqliteSessionStore::create_branch)
        .map(|(branch_id, _)| branch_id)
        .map_err(|error| error.to_string())
}

/// Let a later resume of the session open the branch that is open now.
async fn activate_open_branch(state: &mut TuiWorkerState) -> OmsResult<()> {
    if let Some(live) = state.active.as_mut() {
        return live
            .stack
            .coordinator
            .activate_branch()
            .await
            .map_err(|error| scrub(live, &error));
    }
    let Some(open) = OpenSession::find(state)? else {
        return Ok(());
    };
    open.change(SqliteSessionStore::activate_branch)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

pub(super) async fn handle_fork_command(
    state: &mut TuiWorkerState,
    arg: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    const CODE: &str = "FORK";
    state.missed_session = true;
    let label = arg.split_whitespace().collect::<Vec<_>>().join(" ");
    if label.chars().count() > MAX_TITLE_CHARS {
        let text = format!("A title has at most {MAX_TITLE_CHARS} characters.");
        state.ui.warning(CODE, text).await;
        return false;
    }
    let label = match &state.active {
        Some(live) => scrub_with_redactor(&live.stack.redactor, &label),
        None => label,
    };
    let label = (!label.is_empty()).then_some(label.as_str());
    let forked = match OpenSession::find(state) {
        Ok(Some(open)) => fork(state, &open, label).await,
        Ok(None) => {
            state.ui.warning(CODE, NO_SESSION).await;
            return false;
        }
        Err(problem) => Err(problem),
    };
    let fork = match forked {
        Ok(Some(fork)) => fork,
        Ok(None) => {
            state.ui.warning(CODE, NOTHING_TO_COPY).await;
            return false;
        }
        Err(problem) => {
            let text = format!("The session was not copied: {problem}");
            state.ui.error(CODE, text).await;
            return false;
        }
    };

    let original = state.session_name();
    let target = SessionTarget::Existing {
        session_id: fork.session_id,
        branch_id: fork.active_branch_id,
    };
    match open_session(state, target, CODE, shutdown_rx).await {
        Opening::Running | Opening::HistoryOnly => {
            let text = format!(
                "Session {} is a copy of {original}, and is open now. The original stays as it was.",
                state.session_name()
            );
            state.ui.success(CODE, text).await;
            false
        }
        Opening::Failed => {
            let text = format!(
                "The copy was saved. `/resume {}` opens it.",
                fork.session_id.as_u64()
            );
            state.ui.info(CODE, text).await;
            false
        }
        Opening::ShuttingDown => true,
    }
}

/// Copy the open branch into a new session. `None` if it has no messages.
async fn fork(
    state: &mut TuiWorkerState,
    open: &OpenSession,
    label: Option<&str>,
) -> OmsResult<Option<SessionHeader>> {
    if let Some(live) = state.active.as_mut() {
        // This records what became of the calls of a cancelled turn.
        let recorded = live.stack.coordinator.journal_late_evidence().await;
        recorded.map_err(|error| scrub(live, &error))?;
    }
    open.check_can_be_copied()?;
    let branches = open
        .store
        .list_branches(open.session_id)
        .map_err(|error| error.to_string())?;
    if branches
        .iter()
        .all(|branch| branch.branch_id != open.branch_id || branch.message_count == 0)
    {
        return Ok(None);
    }
    let mut attempt = 1;
    loop {
        let new_id = allocate_next_session_id(&open.store)?;
        match open
            .store
            .fork_session(open.session_id, open.branch_id, new_id, label)
        {
            Ok(header) => return Ok(Some(header)),
            // Another program took the ID in the meantime.
            Err(SdkError::FenceConflict(_)) if attempt < FORK_ID_ATTEMPTS => attempt += 1,
            Err(error) => return Err(error.to_string()),
        }
    }
}

pub(super) async fn handle_tree_command(state: &TuiWorkerState) {
    const CODE: &str = "TREE";
    match OpenSession::find(state) {
        Ok(Some(open)) => match tree_lines(&open.store, open.session_id, open.branch_id) {
            Ok(mut lines) => {
                lines.push("Open one with `/resume <number>` or `/branch <number>`.".to_owned());
                state.ui.info(CODE, state.redact(&lines.join("\n"))).await;
            }
            Err(problem) => state.ui.error(CODE, problem).await,
        },
        Ok(None) => state.ui.warning(CODE, NO_SESSION).await,
        Err(problem) => state.ui.error(CODE, problem).await,
    }
}

pub(super) async fn handle_session_command(state: &TuiWorkerState) {
    const CODE: &str = "SESSION";
    let described = OpenSession::find(state).and_then(|open| {
        open.map(|open| session_lines(&open.store, open.session_id, open.branch_id))
            .transpose()
    });
    match described {
        Ok(Some(mut lines)) => {
            if state.active.is_none() {
                lines.push("No model is running, so this only shows what was saved.".to_owned());
            }
            state.ui.info(CODE, state.redact(&lines.join("\n"))).await;
        }
        Ok(None) => state.ui.info(CODE, NO_SESSION).await,
        Err(problem) => state.ui.error(CODE, problem).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_number_is_only_digits() {
        for (text, number) in [
            ("12", Some(12)),
            ("#7", Some(7)),
            ("0", None),
            ("+1", None),
            ("-1", None),
            ("##1", None),
            ("", None),
            ("one", None),
            ("99999999999999999999", None),
        ] {
            assert_eq!(parse_number(text), number, "{text}");
        }
    }
}
