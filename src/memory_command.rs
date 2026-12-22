//! Memory status, recall and deletion (`oms-next memory ...`).

#![expect(clippy::print_stdout, reason = "command line output")]

use std::{path::Path, sync::Arc};

use oms_admin::json_output::print_json;
use oms_contracts::ExecutionContextScope;
use oms_memory_local::LocalMemorySystem;
use oms_runtime::erase_memory_scope;
use oms_sdk::MemorySystem;
use oms_storage_sqlite::SqliteSessionStore;
use serde::Serialize;
use serde_json::Value;

use crate::{
    config::{MemoryBackendChoice, OmsResult},
    inspection::{MemoryInspectionReport, format_scope_label, query_memory_status_and_recall},
};

fn json_str_field<'a>(val: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(text) = val.get(*key).and_then(Value::as_str) {
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

/// Inspect active memory backend status or run a recall query.
pub fn run_memory_cmd(
    data_dir: &Path,
    choice: MemoryBackendChoice,
    scope: &ExecutionContextScope,
    query: Option<&str>,
    limit: usize,
    json_out: bool,
) -> OmsResult<()> {
    let report: MemoryInspectionReport =
        query_memory_status_and_recall(data_dir, choice, scope, query, limit)?;

    if json_out {
        return print_json(&report);
    }

    let report_val = serde_json::to_value(&report)
        .map_err(|error| format!("failed formatting memory inspection report: {error}"))?;

    println!("oms-next Memory ({}):", report.backend);
    println!("  compiled    : {}", report.compiled);
    println!("  initialized : {}", report.initialized);
    println!("  scope       : {}", report.scope_label);
    if let Some(db_path) = json_str_field(&report_val, &["db_path"]) {
        println!("  db_path     : {db_path}");
    }
    if let Some(entry_count) = report_val.get("entry_count").and_then(Value::as_u64) {
        println!("  entry_count : {entry_count}");
    }
    if let Some(notes_count) = report_val.get("notes_count").and_then(Value::as_u64) {
        println!("  notes_count : {notes_count}");
    }
    if let Some(fts_total) = report_val.get("fts_total_count").and_then(Value::as_u64) {
        println!("  fts_total   : {fts_total}");
    }
    if let Some(hint) = json_str_field(&report_val, &["hint"]) {
        println!("\n{hint}");
    }

    if let Some(needle) = query.map(str::trim).filter(|value| !value.is_empty()) {
        println!("  query       : {needle}");
        let hits = report_val
            .get("hits")
            .or_else(|| report_val.get("results"))
            .and_then(Value::as_array);
        match hits {
            Some(arr) if !arr.is_empty() => {
                println!("  matches     : {}", arr.len());
                for (idx, item) in arr.iter().enumerate() {
                    let key = json_str_field(item, &["key", "id", "title", "label"]).unwrap_or("");
                    let body = json_str_field(item, &["content", "value", "text", "snippet"])
                        .unwrap_or("");
                    let score_suffix = item
                        .get("score")
                        .and_then(Value::as_f64)
                        .map_or_default(|score| format!(" (score={score:.3})"));
                    if !key.is_empty() && !body.is_empty() {
                        println!("    {}. [{}]{} {}", idx + 1, key, score_suffix, body);
                    } else if !body.is_empty() {
                        println!("    {}.{} {}", idx + 1, score_suffix, body);
                    } else {
                        println!("    {}. {}", idx + 1, item);
                    }
                }
            }
            _ => println!("  matches     : 0"),
        }
    }
    Ok(())
}

#[derive(Debug, Serialize)]
struct ForgetOutput {
    scope: String,
    backends: Vec<&'static str>,
    erased_receipts: usize,
    removed_outbox_records: usize,
    removed_replay_attachments: usize,
    removed_blobs: usize,
    affected_sessions: usize,
    /// `false` if deleted text can stay in the log of the session database for now.
    log_cleared: bool,
}

/// Name of a memory backend, and the backend.
type NamedBackend = (&'static str, Arc<dyn MemorySystem>);

/// Every memory backend that has a database in `data_dir`, also those that are not selected.
fn open_existing_backends(data_dir: &Path) -> OmsResult<Vec<NamedBackend>> {
    let mut backends: Vec<NamedBackend> = Vec::new();

    let mnemopi_path = data_dir.join("mnemopi.sqlite");
    if mnemopi_path.is_file() {
        #[cfg(feature = "memory-mnemopi")]
        {
            let memory = oms_memory_mnemopi::MnemopiMemorySystem::open(&mnemopi_path)
                .map_err(|error| format!("failed opening `{}`: {error}", mnemopi_path.display()))?;
            backends.push(("mnemopi", Arc::new(memory)));
        }
        #[cfg(not(feature = "memory-mnemopi"))]
        {
            return Err(format!(
                "nothing was deleted: `{}` holds memory that this build cannot open.\n{}",
                mnemopi_path.display(),
                crate::modules::format_enable_hint("memory-mnemopi", None)
            ));
        }
    }

    let local_path = data_dir.join("memory.sqlite");
    if local_path.is_file() {
        let memory = LocalMemorySystem::open(&local_path)
            .map_err(|error| format!("failed opening `{}`: {error}", local_path.display()))?;
        backends.push(("local", Arc::new(memory)));
    }
    Ok(backends)
}

/// Delete everything that memory keeps for `scope`: the entries of every backend, and what the
/// session database holds to deliver or replay them. Conversations stay.
///
/// Without `confirmed` nothing is deleted.
pub async fn run_memory_forget(
    data_dir: &Path,
    scope: &ExecutionContextScope,
    confirmed: bool,
    json_out: bool,
) -> OmsResult<()> {
    let label = format_scope_label(scope);
    if !confirmed {
        return Err(format!(
            "nothing was deleted: this deletes all memory of `{label}` and cannot be undone. Add `--yes` to delete it, or choose another scope with `--scope`."
        ));
    }

    let (names, backends): (Vec<_>, Vec<_>) = open_existing_backends(data_dir)?.into_iter().unzip();
    let sessions_path = data_dir.join("sessions.sqlite");
    if backends.is_empty() && !sessions_path.is_file() {
        return Err(format!("no memory found in `{}`", data_dir.display()));
    }
    let sessions = SqliteSessionStore::open(&sessions_path)
        .map_err(|error| format!("failed to open sessions.sqlite: {error}"))?;
    let erasure = erase_memory_scope(&sessions, &backends, scope)
        .await
        .map_err(|error| {
            format!("failed deleting the memory of `{label}`: {error}. You can run it again.")
        })?;

    let output = ForgetOutput {
        scope: label,
        backends: names,
        erased_receipts: erasure.erased_receipts.len(),
        removed_outbox_records: erasure.removed_outbox_records,
        removed_replay_attachments: erasure.removed_replay_attachments,
        removed_blobs: erasure.removed_blobs,
        affected_sessions: erasure.affected_sessions,
        log_cleared: erasure.wal_truncated,
    };
    if json_out {
        return print_json(&output);
    }
    println!("Deleted the memory of {}:", output.scope);
    println!("  backends          : {}", output.backends.join(", "));
    println!("  prompt records    : {}", output.erased_receipts);
    println!("  pending records   : {}", output.removed_outbox_records);
    println!(
        "  replay payloads   : {}",
        output.removed_replay_attachments
    );
    println!("  sessions affected : {}", output.affected_sessions);
    println!("Conversations are still in the saved sessions. Only memory was deleted.");
    if output.affected_sessions > 0 {
        println!("A session that is open now must be resumed before it can continue.");
    }
    if !output.log_cleared {
        println!(
            "Another program has the session database open, so deleted text can stay in its log until that program ends."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[tokio::test]
    async fn forget_deletes_only_the_chosen_scope_and_only_when_confirmed() {
        let dir = std::env::temp_dir().join(format!("oms-next-forget-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let project = oms_store::project_context_scope(dir.join("project"));
        let user = ExecutionContextScope::UserGlobal;
        {
            let memory = LocalMemorySystem::open(dir.join("memory.sqlite")).unwrap();
            memory
                .add_note(&project, "deploy", "use the blue cluster")
                .unwrap();
            memory.add_note(&user, "editor", "vim").unwrap();
        }
        let entries = |scope: &ExecutionContextScope| {
            query_memory_status_and_recall(&dir, MemoryBackendChoice::Local, scope, None, 10)
                .unwrap()
                .entry_count
        };

        let refused = run_memory_forget(&dir, &project, false, true).await;
        assert!(refused.unwrap_err().contains("--yes"));
        assert_eq!(entries(&project), 1);

        run_memory_forget(&dir, &project, true, true).await.unwrap();
        assert_eq!(entries(&project), 0);
        assert_eq!(entries(&user), 1);
        fs::remove_dir_all(&dir).unwrap();
    }
}
