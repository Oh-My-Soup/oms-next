//! `oms-next session list`.

#![expect(clippy::print_stdout, reason = "command line output")]

use std::path::Path;

use oms_admin::{json_output::print_json, terminal_text::clean_terminal_text};
use oms_sdk::SessionStore;
use oms_storage_sqlite::SqliteSessionStore;
use oms_store::execution_context_key;
use serde::Serialize;

use crate::config::OmsResult;

#[derive(Debug, Serialize)]
struct SessionListItem {
    session_id: u64,
    active_branch_id: u64,
    revision: u64,
    lease_epoch: u64,
    move_state: String,
    context_key: String,
    title: Option<String>,
    message_count: u64,
    created_at_unix_ms: u64,
    updated_at_unix_ms: u64,
}

pub async fn run_session_list(
    data_dir: &Path,
    limit: usize,
    offset: usize,
    json_out: bool,
) -> OmsResult<()> {
    let db_path = data_dir.join("sessions.sqlite");
    let mut items = Vec::new();

    if db_path.is_file() {
        let store = SqliteSessionStore::open(&db_path)
            .map_err(|error| format!("failed to open `{}`: {error}", db_path.display()))?;
        let listed = store.list_sessions(limit, offset).map_err(|error| {
            format!(
                "failed listing sessions in `{}`: {error}",
                db_path.display()
            )
        })?;
        for row in listed {
            let sid = row.session_id;
            let title = store.get_title(sid).ok().flatten();
            let context_key = store.load_header(sid).await.ok().flatten().map_or_else(
                || "unknown".to_owned(),
                |header| execution_context_key(&header.context_scope),
            );
            items.push(SessionListItem {
                session_id: sid.as_u64(),
                active_branch_id: row.active_branch_id.as_u64(),
                revision: row.revision,
                lease_epoch: row.lease_epoch.as_u64(),
                move_state: row.move_state,
                context_key,
                title,
                message_count: row.message_count,
                created_at_unix_ms: row.created_at_unix_ms,
                updated_at_unix_ms: row.updated_at_unix_ms,
            });
        }
    }

    if json_out {
        print_json(&items)?;
    } else {
        println!("OMS Sessions in {} ({}):", db_path.display(), items.len());
        if items.is_empty() {
            println!("  (no sessions found)");
        } else {
            for item in &items {
                let title_str = item
                    .title
                    .as_deref()
                    .filter(|title| !title.trim().is_empty())
                    .map_or_default(|title| format!(" — {title}"));
                println!(
                    "  #{}  branch={}  rev={}  msgs={}  state={}  context={}{}",
                    item.session_id,
                    item.active_branch_id,
                    item.revision,
                    item.message_count,
                    item.move_state,
                    clean_terminal_text(&item.context_key),
                    clean_terminal_text(&title_str)
                );
            }
        }
    }
    Ok(())
}
