//! Opt-in CLI runners for `worktree`/`wt`, `commit`, and `ttsr`.

#![forbid(unsafe_code)]
#![cfg_attr(
    any(
        feature = "worktree",
        feature = "tool-git",
        feature = "middleware-core"
    ),
    expect(clippy::print_stdout, reason = "command line output")
)]

use std::path::Path;

#[cfg(any(
    feature = "worktree",
    feature = "tool-git",
    feature = "middleware-core"
))]
use oms_admin::json_output::print_json;

use crate::config::OmsResult;
#[cfg(not(all(
    feature = "worktree",
    feature = "tool-git",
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
        force: bool,
    },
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
        AddWorktreeRequest, BranchName, ClearWorktreesRequest, RemoveWorktreeRequest,
        WorktreeCheckoutMode, WorktreeConfig, WorktreeError, WorktreeId, WorktreeManager,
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
            let mut request = AddWorktreeRequest::for_branch(workspace, branch_name.clone());
            let added = match manager.add(request.clone()).await {
                Err(WorktreeError::BranchAlreadyExists { .. }) => {
                    request.checkout_mode = WorktreeCheckoutMode::ExistingBranch {
                        branch: branch_name,
                    };
                    manager.add(request).await
                }
                added => added,
            };
            let created = added.map_err(|error| format!("failed creating worktree: {error}"))?;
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
        WorktreeAction::Clear {
            all,
            dry_run,
            force,
        } => {
            let report = manager
                .clear_worktrees(ClearWorktreesRequest {
                    source_dir: Some(workspace.to_path_buf()),
                    include_live: all,
                    dry_run,
                    force,
                })
                .await
                .map_err(|error| format!("failed clearing worktrees: {error}"))?;
            if json_out {
                return print_json(&report);
            }
            print_clear_report(&report, dry_run);
            Ok(())
        }
    }
}

#[cfg(feature = "worktree")]
fn print_clear_report(report: &oms_worktree::ClearWorktreesReport, dry_run: bool) {
    if dry_run {
        println!(
            "Would remove {} worktree(s), and keep {}. Nothing was changed.",
            report.would_remove.len(),
            report.kept.len()
        );
    } else {
        println!(
            "Removed {} worktree(s), kept {}, failed {}.",
            report.removed.len(),
            report.kept.len(),
            report.failed.len()
        );
    }

    for id in &report.would_remove {
        println!("  would remove {id}");
    }
    for id in &report.removed {
        println!("  removed {id}");
    }
    for entry in &report.protected {
        println!(
            "  kept {} at {}: {}",
            entry.id,
            entry.path.display(),
            entry.reason
        );
    }
    for failure in &report.failed {
        println!(
            "  failed {} at {}: {}",
            failure.id,
            failure.path.display(),
            failure.error
        );
    }
    if !report.protected.is_empty() {
        println!("Use `--force` to remove these too, with the changes in them.");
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
    use oms_tool_git::{CommitRequest, VcsBackend, VcsPreference, lint_commit_message};

    let backend = VcsBackend::detect(workspace, VcsPreference::Auto).map_err(|error| {
        format!(
            "failed detecting repository in `{}`: {error}",
            workspace.display()
        )
    })?;
    let status = backend
        .status(
            &oms_tool_git::StatusRequest::default(),
            CancelSignal::never(),
        )
        .await
        .map_err(|error| format!("failed reading VCS status: {error}"))?;

    let Some(msg) = message.map(str::trim).filter(|text| !text.is_empty()) else {
        if json_out {
            return print_json(&status);
        }
        println!(
            "Repository ({}): staged: {}, unstaged: {}, untracked: {}, conflicted: {}",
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
        stage_tracked_changes(&backend).await?;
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
    for skipped in &result.skipped {
        println!("  note: {skipped}");
    }
    Ok(())
}

/// Stage what `git commit -a` stages: all changes of tracked files, but no new files, which can be
/// secrets such as `.env`.
#[cfg(feature = "tool-git")]
async fn stage_tracked_changes(backend: &oms_tool_git::VcsBackend) -> OmsResult<()> {
    use oms_sdk::CancelSignal;
    use oms_tool_git::{MAX_PATHS_PER_REQUEST, SafeRepoPath, StatusRequest};

    let request = StatusRequest {
        include_untracked: false,
        ..StatusRequest::default()
    };
    let status = backend
        .status(&request, CancelSignal::never())
        .await
        .map_err(|error| format!("failed reading VCS status: {error}"))?;

    let paths = status
        .entries
        .iter()
        // Git does not find a path whose removal is staged already.
        .filter(|entry| !matches!(entry.worktree_status, ' ' | '?' | '!'))
        .map(|entry| {
            SafeRepoPath::parse(&entry.path)
                .map_err(|error| format!("cannot stage `{}`: {error}", entry.path))
        })
        .collect::<OmsResult<Vec<_>>>()?;
    for batch in paths.chunks(MAX_PATHS_PER_REQUEST) {
        backend
            .stage_paths(batch, CancelSignal::never())
            .await
            .map_err(|error| format!("failed staging paths: {error}"))?;
    }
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

/// Run `oms-next ttsr list|test` backed by `oms_middleware_core::TtsrRuleEngine`.
#[cfg(feature = "middleware-core")]
pub fn run_ttsr_cmd(
    workspace: &Path,
    data_dir: &Path,
    action: TtsrAction,
    json_out: bool,
) -> OmsResult<()> {
    use oms_contracts::ExecutionContextScope;

    use crate::runtime_stack::middleware::{build_ttsr_engines, core_middleware_identity};

    let (_, identity) = core_middleware_identity()?;
    let mut notices = Vec::new();
    let engines = build_ttsr_engines(identity, data_dir, Some(workspace), &mut notices)?;

    match action {
        TtsrAction::List => {
            let rule_ids = engines.all_rule_ids();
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
            let (matched_rule_ids, input_truncated) = engines.evaluate_text(
                &snippet,
                tool.as_deref(),
                &ExecutionContextScope::UserGlobal,
            );
            if json_out {
                return print_json(&serde_json::json!({
                    "matched_count": matched_rule_ids.len(),
                    "matched_rule_ids": matched_rule_ids,
                    "truncated": input_truncated,
                }));
            }
            if matched_rule_ids.is_empty() {
                println!("No TTSR rules matched the snippet.");
            } else {
                println!("Matched {} TTSR rule(s):", matched_rule_ids.len());
                for rule_id in &matched_rule_ids {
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
