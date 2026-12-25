//! Lists of stored sessions and branches.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::{SystemTime, UNIX_EPOCH},
};

use oms_contracts::{BranchId, SessionId};
use oms_frontend_tui::{SessionEntry, format_age};
use oms_sdk::SdkError;
use oms_storage_sqlite::{BranchSummary, SessionSummary, SqliteSessionStore};

use super::{
    TuiWorkerState,
    ui::{counted, excerpt},
};
use crate::{
    config::OmsResult,
    inspection::format_scope_label,
    session_resume::{is_from_elsewhere, is_subagent_title, open_session_store, workspace_scope},
};

/// Most sessions in the picker.
const MAX_LISTED: usize = 100;
/// Most sessions in the tree.
const MAX_FAMILY: usize = 100;
/// Longest quote of a message in a list, in characters.
const QUOTE_CHARS: usize = 60;

/// The sessions that the user can go back to, the most recently used one first, and whether there
/// are more.
pub(super) async fn list_sessions(state: &TuiWorkerState) -> OmsResult<(Vec<SessionEntry>, bool)> {
    let Some(store) = open_session_store(&state.opts.data_dir)? else {
        return Ok((Vec::new(), false));
    };
    // Counting the messages of many long sessions takes a while.
    let listed = tokio::task::spawn_blocking(move || recent_sessions(&store))
        .await
        .map_err(|error| format!("the search for sessions stopped: {error}"))?;
    let mut summaries =
        listed.map_err(|error| format!("The saved sessions were not read: {error}"))?;
    let has_more = summaries.len() > MAX_LISTED;
    summaries.truncate(MAX_LISTED);

    let here = workspace_scope(&state.opts).ok();
    let mut entries: Vec<SessionEntry> = summaries
        .into_iter()
        .map(|summary| {
            let clean = |text: Option<String>| text.map(|text| state.redact(&text));
            let SessionSummary {
                header,
                title,
                active_branch,
                ..
            } = summary;
            SessionEntry {
                session_id: header.session_id,
                branch_id: active_branch.branch_id,
                title: clean(title),
                first_message: clean(active_branch.first_user_text),
                last_message: clean(active_branch.last_user_text),
                turn_count: active_branch.user_message_count,
                updated_at_ms: header.updated_at_unix_ms,
                is_current: state.is_open(&header),
                is_elsewhere: here
                    .as_ref()
                    .is_some_and(|here| is_from_elsewhere(&header, here)),
            }
        })
        .collect();
    if !state.pinned_sessions.is_empty() {
        entries.sort_by_key(|entry| !state.pinned_sessions.contains(&entry.session_id));
    }
    Ok((entries, has_more))
}

/// The sessions of the user, at least one more than the picker lists if there are so many. Those of
/// subagents lie between them.
fn recent_sessions(store: &SqliteSessionStore) -> Result<Vec<SessionSummary>, SdkError> {
    let mut limit = MAX_LISTED.saturating_add(1);
    loop {
        let mut summaries = store.list_recent_sessions(limit)?;
        let is_all = summaries.len() < limit;
        summaries.retain(|summary| !is_subagent_title(summary.title.as_deref()));
        if is_all || summaries.len() > MAX_LISTED {
            return Ok(summaries);
        }
        limit = limit.saturating_mul(4);
    }
}

/// One line for each branch. The open one is marked.
pub(super) fn branch_lines(branches: &[BranchSummary], open: BranchId) -> Vec<String> {
    let now = now_ms();
    branches
        .iter()
        .map(|branch| {
            let mark = if branch.branch_id == open { "▸" } else { " " };
            let parts = [
                Some(format!(
                    "{mark} branch {} · {}",
                    branch.branch_id.as_u64(),
                    counted(branch.message_count, "message")
                )),
                branch
                    .last_message_at_unix_ms
                    .map(|at| format_age(now.saturating_sub(at))),
                branch
                    .last_user_text
                    .as_deref()
                    .map(|text| excerpt(text, QUOTE_CHARS)),
            ];
            parts.into_iter().flatten().collect::<Vec<_>>().join(" · ")
        })
        .collect()
}

/// The session, what it was forked from, and all their forks. Below the open session are its
/// branches.
pub(super) fn tree_lines(
    store: &SqliteSessionStore,
    session_id: SessionId,
    branch_id: BranchId,
) -> OmsResult<Vec<String>> {
    let failed = |error| format!("The sessions were not read: {error}");
    let family = store
        .load_session_family(session_id, MAX_FAMILY)
        .map_err(failed)?;
    let branches = store.list_branches(session_id).map_err(failed)?;

    let members: BTreeSet<SessionId> = family
        .iter()
        .map(|member| member.header.session_id)
        .collect();
    let mut forks: BTreeMap<Option<SessionId>, Vec<&SessionSummary>> = BTreeMap::new();
    for member in &family {
        // A parent that is not here any more leaves its fork at the top.
        let parent = member
            .fork
            .as_ref()
            .map(|fork| fork.parent_session_id)
            .filter(|parent| members.contains(parent));
        forks.entry(parent).or_default().push(member);
    }

    let mut lines = Vec::new();
    // The forks of a session come right below it, so the last one waiting is drawn next.
    let mut waiting: Vec<(usize, &SessionSummary)> = forks
        .remove(&None)
        .unwrap_or_default()
        .into_iter()
        .rev()
        .map(|root| (0, root))
        .collect();
    while let Some((depth, session)) = waiting.pop() {
        let id = session.header.session_id;
        let indent = "   ".repeat(depth);
        let joint = if depth == 0 { "" } else { "└─ " };
        let mark = if id == session_id { " ◂ open" } else { "" };
        lines.push(format!("{indent}{joint}{}{mark}", session_text(session)));
        if id == session_id && branches.len() > 1 {
            lines.extend(
                branch_lines(&branches, branch_id)
                    .into_iter()
                    .map(|line| format!("{indent}   {line}")),
            );
        }
        let below = forks.remove(&Some(id)).unwrap_or_default();
        waiting.extend(below.into_iter().rev().map(|fork| (depth + 1, fork)));
    }
    if family.len() == MAX_FAMILY {
        lines.push(format!("Only {MAX_FAMILY} sessions are shown."));
    }
    Ok(lines)
}

fn session_text(session: &SessionSummary) -> String {
    let branch = &session.active_branch;
    let name = session.title.as_ref().or(branch.first_user_text.as_ref());
    let parts = [
        Some(match name {
            Some(name) => format!(
                "#{} {}",
                session.header.session_id.as_u64(),
                excerpt(name, QUOTE_CHARS)
            ),
            None => format!("#{}", session.header.session_id.as_u64()),
        }),
        Some(counted(branch.message_count, "message")),
        session
            .fork
            .as_ref()
            .map(|fork| format!("from branch {}", fork.from_branch_id.as_u64())),
    ];
    parts.into_iter().flatten().collect::<Vec<_>>().join(" · ")
}

/// What is stored about the open session.
pub(super) fn session_lines(
    store: &SqliteSessionStore,
    session_id: SessionId,
    branch_id: BranchId,
) -> OmsResult<Vec<String>> {
    let failed = |error| format!("The session was not read: {error}");
    let summary = store
        .load_session_summary(session_id)
        .map_err(failed)?
        .ok_or_else(|| format!("Session {} was not saved.", session_id.as_u64()))?;
    let branches = store.list_branches(session_id).map_err(failed)?;
    let now = now_ms();
    let header = &summary.header;
    let messages = branches
        .iter()
        .find(|branch| branch.branch_id == branch_id)
        .map_or(0, |branch| branch.message_count);
    let mut lines = vec![
        match &summary.title {
            Some(title) => format!("Session #{} “{title}”", session_id.as_u64()),
            None => format!(
                "Session #{}. `/rename <title>` gives it a name.",
                session_id.as_u64()
            ),
        },
        format!(
            "  Branch     {} of {}, with {}",
            branch_id.as_u64(),
            branches.len(),
            counted(messages, "message")
        ),
    ];
    if let Some(fork) = &summary.fork {
        lines.push(format!(
            "  Fork of    session #{}, branch {}",
            fork.parent_session_id.as_u64(),
            fork.from_branch_id.as_u64()
        ));
    }
    lines.extend([
        format!(
            "  Started    {}",
            format_age(now.saturating_sub(header.created_at_unix_ms))
        ),
        format!(
            "  Last used  {}",
            format_age(now.saturating_sub(header.updated_at_unix_ms))
        ),
        format!("  Scope      {}", format_scope_label(&header.context_scope)),
        format!(
            "  Saved as   revision {}, lease {}",
            header.revision,
            header.lease_epoch.as_u64()
        ),
    ]);
    Ok(lines)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}
