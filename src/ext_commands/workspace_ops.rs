//! Opt-in CLI runners for `worktree`/`wt`, `commit`, `jobs`, `schedule`, and `ttsr`.

#![forbid(unsafe_code)]
#![cfg_attr(
    any(
        feature = "worktree",
        feature = "tool-git",
        feature = "async-jobs",
        feature = "middleware-core"
    ),
    expect(clippy::print_stdout, reason = "command line output")
)]

use std::path::Path;

#[cfg(any(
    feature = "worktree",
    feature = "tool-git",
    feature = "async-jobs",
    feature = "middleware-core"
))]
use oms_admin::json_output::print_json;

use crate::config::OmsResult;
#[cfg(not(all(
    feature = "worktree",
    feature = "tool-git",
    feature = "async-jobs",
    feature = "middleware-core"
)))]
use crate::modules::format_enable_hint;

/// Action for `oms-next worktree` / `oms-next wt`.
#[derive(Debug, Clone)]
pub enum WorktreeAction {
    List,
    Add {
        branch: String,
    },
    Remove {
        id: String,
        delete_branch: bool,
        force: bool,
    },
    Clear {
        all: bool,
        dry_run: bool,
    },
}

/// Action for `oms-next schedule`.
#[derive(Debug, Clone)]
pub enum ScheduleAction {
    List { session_id: Option<u64> },
    Cancel { id: String },
}

/// Action for `oms-next ttsr`.
#[derive(Debug, Clone)]
pub enum TtsrAction {
    List,
    Test {
        snippet: String,
        tool: Option<String>,
    },
}

/// Run `oms-next worktree` / `oms-next wt`.
#[cfg(feature = "worktree")]
pub async fn run_worktree_cmd(
    workspace: &Path,
    data_dir: &Path,
    action: WorktreeAction,
    json_out: bool,
) -> OmsResult<()> {
    use oms_worktree::{
        AddWorktreeRequest, BranchName, ClearWorktreesOptions, RemoveWorktreeRequest,
        WorktreeConfig, WorktreeId, WorktreeManager,
    };

    let root = data_dir.join("worktrees");
    let manager = WorktreeManager::new(WorktreeConfig::new(root))
        .map_err(|error| format!("failed opening worktree manager: {error}"))?;

    match action {
        WorktreeAction::List => {
            let entries = manager
                .list(Some(workspace))
                .map_err(|error| format!("failed listing worktrees: {error}"))?;
            if json_out {
                return print_json(&entries);
            }
            if entries.is_empty() {
                println!("No managed worktrees found for `{}`.", workspace.display());
            } else {
                println!("Managed Worktrees ({}):", entries.len());
                for entry in &entries {
                    let branch = entry
                        .branch
                        .as_ref()
                        .map_or_else(|| "-".to_owned(), ToString::to_string);
                    let status = if entry.is_orphaned() {
                        "orphaned"
                    } else {
                        "active"
                    };
                    println!(
                        "  {} [{}] branch={} path={}",
                        entry.id,
                        status,
                        branch,
                        entry.path.display()
                    );
                }
            }
            Ok(())
        }
        WorktreeAction::Add { branch } => {
            let branch_name = BranchName::parse(&branch)
                .map_err(|error| format!("invalid branch name `{branch}`: {error}"))?;
            let created = manager
                .add(AddWorktreeRequest::for_branch(workspace, branch_name))
                .await
                .map_err(|error| format!("failed creating worktree: {error}"))?;
            if json_out {
                return print_json(&created);
            }
            println!(
                "Created worktree `{}` at `{}`.",
                created.id,
                created.path.display()
            );
            Ok(())
        }
        WorktreeAction::Remove {
            id,
            delete_branch,
            force,
        } => {
            let wt_id = WorktreeId::parse(&id)
                .map_err(|error| format!("invalid worktree id `{id}`: {error}"))?;
            let mut req = RemoveWorktreeRequest::new(wt_id);
            req.delete_branch = delete_branch;
            req.force = force;
            let report = manager
                .remove(req)
                .await
                .map_err(|error| format!("failed removing worktree: {error}"))?;
            if json_out {
                return print_json(&report);
            }
            println!(
                "Removed worktree `{}` (`{}`).",
                report.id,
                report.removed_path.display()
            );
            Ok(())
        }
        WorktreeAction::Clear { all, dry_run } => {
            let report = manager
                .clear(ClearWorktreesOptions {
                    include_live: all,
                    dry_run,
                })
                .await
                .map_err(|error| format!("failed clearing worktrees: {error}"))?;
            if json_out {
                return print_json(&report);
            }
            println!(
                "Worktree clear (dry_run={dry_run}): removed {}, kept {}, failed {}.",
                report.removed.len(),
                report.kept.len(),
                report.failed.len()
            );
            Ok(())
        }
    }
}

#[cfg(not(feature = "worktree"))]
pub async fn run_worktree_cmd(
    _workspace: &Path,
    _data_dir: &Path,
    _action: WorktreeAction,
    _json_out: bool,
) -> OmsResult<()> {
    Err(format_enable_hint("worktree", None))
}

/// Run `oms-next commit` using `oms-tool-git`.
#[cfg(feature = "tool-git")]
pub async fn run_commit_cmd(
    workspace: &Path,
    message: Option<&str>,
    stage_all: bool,
    dry_run: bool,
    json_out: bool,
) -> OmsResult<()> {
    use oms_sdk::CancelSignal;
    use oms_tool_git::{
        CommitRequest, StatusRequest, VcsBackend, VcsPreference, lint_commit_message,
    };

    let backend = VcsBackend::detect(workspace, VcsPreference::Auto).map_err(|error| {
        format!(
            "failed detecting repository in `{}`: {error}",
            workspace.display()
        )
    })?;
    let status = backend
        .status(&StatusRequest::default(), CancelSignal::never())
        .await
        .map_err(|error| format!("failed reading VCS status: {error}"))?;

    let Some(msg) = message.map(str::trim).filter(|text| !text.is_empty()) else {
        if json_out {
            return print_json(&status);
        }
        println!(
            "Repository ({}) — staged: {}, unstaged: {}, untracked: {}, conflicted: {}",
            backend.kind().as_str(),
            status.summary.staged,
            status.summary.unstaged,
            status.summary.untracked,
            status.summary.conflicted
        );
        for entry in &status.entries {
            println!(
                "  {}{} {}",
                entry.index_status, entry.worktree_status, entry.path
            );
        }
        println!(
            "Pass `-m \"<type>(<scope>): <summary>\"` to lint and create a Conventional Commit."
        );
        return Ok(());
    };

    let lint = lint_commit_message(msg);
    if !lint.valid {
        let reasons: Vec<String> = lint
            .issues
            .iter()
            .map(|issue| format!("{}: {}", issue.code, issue.message))
            .collect();
        return Err(format!(
            "commit message failed Conventional Commit lint:\n  {}",
            reasons.join("\n  ")
        ));
    }

    if dry_run {
        if json_out {
            return print_json(&serde_json::json!({
                "dry_run": true,
                "valid": lint.valid,
                "issues": lint.issues,
                "staged": status.summary.staged,
                "unstaged": status.summary.unstaged,
            }));
        }
        println!(
            "Commit message passed Conventional Commit lint (dry-run; {} staged, {} unstaged).",
            status.summary.staged, status.summary.unstaged
        );
        return Ok(());
    }

    if stage_all {
        let paths: Vec<oms_tool_git::SafeRepoPath> = status
            .entries
            .iter()
            .filter_map(|entry| oms_tool_git::SafeRepoPath::parse(&entry.path).ok())
            .collect();
        if !paths.is_empty() {
            backend
                .stage_paths(&paths, CancelSignal::never())
                .await
                .map_err(|error| format!("failed staging paths: {error}"))?;
        }
    }

    let request = CommitRequest {
        message: msg.to_owned(),
        allow_empty: false,
        amend: false,
        no_verify: false,
        author: None,
        paths: Vec::new(),
    };
    let result = backend
        .commit(&request, CancelSignal::never())
        .await
        .map_err(|error| format!("commit failed: {error}"))?;
    if json_out {
        return print_json(&result);
    }
    let oid_text = result
        .oid
        .as_ref()
        .map_or_else(|| "committed".to_owned(), ToString::to_string);
    println!("Committed {oid_text} ({}).", result.subject);
    Ok(())
}

#[cfg(not(feature = "tool-git"))]
pub async fn run_commit_cmd(
    _workspace: &Path,
    _message: Option<&str>,
    _stage_all: bool,
    _dry_run: bool,
    _json_out: bool,
) -> OmsResult<()> {
    Err(format_enable_hint("tool-git", Some("oms/tool-git")))
}

/// Run `oms-next jobs` reporting durable schedule & async-job host state.
#[cfg(feature = "async-jobs")]
pub fn run_jobs_cmd(data_dir: &Path, action: &str, json_out: bool) -> OmsResult<()> {
    use oms_async_jobs::{ScheduleStore as _, SqliteScheduleStore};

    let db_path = data_dir.join("schedules.sqlite");
    let count = if db_path.is_file() {
        let store = SqliteScheduleStore::open(&db_path)
            .map_err(|error| format!("failed opening `{}`: {error}", db_path.display()))?;
        store
            .load_all()
            .map_err(|error| format!("failed listing schedules: {error}"))?
            .len()
    } else {
        0
    };

    if json_out {
        return print_json(&serde_json::json!({
            "action": action,
            "async_jobs_compiled": true,
            "persisted_schedules": count,
            "schedules_db": db_path.display().to_string(),
        }));
    }
    println!("Async Jobs (`oms-async-jobs`): compiled and active.");
    println!("  Action:              {action}");
    println!("  Persisted schedules: {count}");
    println!("  Live in-session background jobs are managed via the `wait` tool and `/jobs`.");
    Ok(())
}

#[cfg(not(feature = "async-jobs"))]
pub fn run_jobs_cmd(_data_dir: &Path, _action: &str, _json_out: bool) -> OmsResult<()> {
    Err(format_enable_hint("async-jobs", Some("oms/async-jobs")))
}

/// Run `oms-next schedule list|cancel` backed by `SqliteScheduleStore`.
#[cfg(feature = "async-jobs")]
pub fn run_schedule_cmd(data_dir: &Path, action: ScheduleAction, json_out: bool) -> OmsResult<()> {
    use oms_async_jobs::{
        ScheduleId, ScheduleStatus, ScheduleStore as _, SqliteScheduleStore, format_schedule_list,
    };
    use oms_contracts::SessionId;

    let db_path = data_dir.join("schedules.sqlite");
    let store = SqliteScheduleStore::open(&db_path)
        .map_err(|error| format!("failed opening `{}`: {error}", db_path.display()))?;
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|dur| u64::try_from(dur.as_millis()).ok())
        .unwrap_or(0);

    match action {
        ScheduleAction::List { session_id } => {
            let records = match session_id {
                Some(sid) => store.list_for_session(SessionId::new(sid), true),
                None => store.load_all(),
            }
            .map_err(|error| format!("failed listing schedules: {error}"))?;
            if json_out {
                return print_json(&records);
            }
            if records.is_empty() {
                println!("No persisted schedules found.");
            } else {
                println!("{}", format_schedule_list(&records, now_ms));
            }
            Ok(())
        }
        ScheduleAction::Cancel { id } => {
            let sched_id = ScheduleId::new(&id)
                .map_err(|error| format!("invalid schedule id `{id}`: {error}"))?;
            let cancelled = if let Some(mut record) = store
                .get(&sched_id)
                .map_err(|error| format!("failed loading schedule `{id}`: {error}"))?
            {
                record.status = ScheduleStatus::Cancelled;
                record.updated_at_unix_ms = now_ms;
                store
                    .update(record)
                    .map_err(|error| format!("failed cancelling schedule `{id}`: {error}"))?;
                true
            } else {
                false
            };
            if json_out {
                return print_json(&serde_json::json!({
                    "id": id,
                    "cancelled": cancelled,
                }));
            }
            if cancelled {
                println!("Cancelled schedule `{id}`.");
            } else {
                println!("Schedule `{id}` not found.");
            }
            Ok(())
        }
    }
}

#[cfg(not(feature = "async-jobs"))]
pub fn run_schedule_cmd(
    _data_dir: &Path,
    _action: ScheduleAction,
    _json_out: bool,
) -> OmsResult<()> {
    Err(format_enable_hint("async-jobs", Some("oms/async-jobs")))
}

/// Run `oms-next ttsr list|test` backed by `oms_middleware_core::TtsrRuleEngine`.
#[cfg(feature = "middleware-core")]
pub fn run_ttsr_cmd(
    workspace: &Path,
    data_dir: &Path,
    action: TtsrAction,
    json_out: bool,
) -> OmsResult<()> {
    use oms_contracts::ExecutionContextScope;

    use crate::runtime_stack::middleware::{build_ttsr_engine, core_middleware_identity};

    let (_, identity) = core_middleware_identity()?;
    let mut notices = Vec::new();
    let engine = build_ttsr_engine(identity, data_dir, Some(workspace), &mut notices);

    match action {
        TtsrAction::List => {
            let rule_ids: Vec<String> = engine
                .ordered_rule_ids()
                .into_iter()
                .map(ToOwned::to_owned)
                .collect();
            if json_out {
                return print_json(&serde_json::json!({
                    "rule_count": rule_ids.len(),
                    "rule_ids": rule_ids,
                    "notices": notices,
                }));
            }
            println!("TTSR Rule Engine: {} rule(s) loaded.", rule_ids.len());
            for id in &rule_ids {
                println!("  - {id}");
            }
            for notice in &notices {
                println!("  note: {notice}");
            }
            Ok(())
        }
        TtsrAction::Test { snippet, tool } => {
            let eval = engine.evaluate_text(
                &snippet,
                tool.as_deref(),
                &ExecutionContextScope::UserGlobal,
            );
            if json_out {
                return print_json(&serde_json::json!({
                    "matched_count": eval.matched_rule_ids.len(),
                    "matched_rule_ids": eval.matched_rule_ids,
                    "truncated": eval.input_truncated,
                }));
            }
            if eval.matched_rule_ids.is_empty() {
                println!("No TTSR rules matched the snippet.");
            } else {
                println!("Matched {} TTSR rule(s):", eval.matched_rule_ids.len());
                for rule_id in &eval.matched_rule_ids {
                    println!("  - {rule_id}");
                }
            }
            Ok(())
        }
    }
}

#[cfg(not(feature = "middleware-core"))]
pub fn run_ttsr_cmd(
    _workspace: &Path,
    _data_dir: &Path,
    _action: TtsrAction,
    _json_out: bool,
) -> OmsResult<()> {
    Err(format_enable_hint("middleware-core", None))
}
