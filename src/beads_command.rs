//! Commands on the Beads issue DAG (`oms-next beads ...`).

#![cfg_attr(
    feature = "tool-board",
    expect(clippy::print_stdout, reason = "command line output")
)]

use std::path::Path;

#[cfg(feature = "tool-board")]
use oms_admin::{json_output::print_json, terminal_text::clean_terminal_text};
#[cfg(feature = "tool-board")]
use oms_platform_user::user_name;

use crate::config::OmsResult;

/// CLI action dispatched by `oms-next beads ...`.
#[derive(Debug, Clone)]
pub enum BeadsAction {
    List,
    Ready,
    Add {
        title: String,
        priority: u8,
        actor: String,
    },
    Claim {
        id: String,
        actor: String,
    },
    Close {
        id: String,
        reason: String,
    },
    Dep {
        child: String,
        blocker: String,
    },
}

/// Operate directly on the Verus-verified Beads DAG store (`oms-next beads ...`).
pub fn run_beads_cmd(workspace: &Path, action: BeadsAction, json_out: bool) -> OmsResult<()> {
    #[cfg(feature = "tool-board")]
    {
        run_beads_cmd_compiled(workspace, action, json_out)
    }

    #[cfg(not(feature = "tool-board"))]
    {
        let _ = (workspace, action, json_out);
        Err(crate::modules::format_enable_hint(
            "tool-board",
            Some("oms/tool-board"),
        ))
    }
}

/// Print a line with text from the workspace, which a stranger can have written.
#[cfg(feature = "tool-board")]
fn print_line(line: &str) {
    println!("{}", clean_terminal_text(line));
}

#[cfg(feature = "tool-board")]
fn print_beads_issues_human(heading: &str, issues: &[oms_tool_board::BeadsIssue]) {
    println!("{heading} ({}):", issues.len());
    if issues.is_empty() {
        println!("  (none)");
        return;
    }
    for issue in issues {
        let assignee = issue
            .assignee
            .as_deref()
            .filter(|name| !name.is_empty())
            .map_or_default(|name| format!(" @{name}"));
        let blockers = if issue.blocked_by.is_empty() {
            String::new()
        } else {
            let ids: Vec<&str> = issue
                .blocked_by
                .iter()
                .map(|blocker| blocker.id.as_str())
                .collect();
            format!(" [blocked by: {}]", ids.join(", "))
        };
        print_line(&format!(
            "  {} [P{}] [{}] {}{}{}",
            issue.id,
            issue.priority,
            issue.status.as_str(),
            issue.title,
            assignee,
            blockers
        ));
    }
}

#[cfg(feature = "tool-board")]
fn run_beads_cmd_compiled(workspace: &Path, action: BeadsAction, json_out: bool) -> OmsResult<()> {
    use oms_tool_board::{BeadsError, BeadsRepository, CreateIssueInput, UpdateIssueInput};

    match action {
        BeadsAction::List => {
            let issues = match BeadsRepository::open(workspace) {
                Ok(repo) => repo
                    .list(None, 50, 0)
                    .map_err(|error| format!("failed listing beads: {error}"))?,
                Err(BeadsError::NotInitialized(_)) => Vec::new(),
                Err(err) => return Err(format!("failed opening beads repository: {err}")),
            };
            if json_out {
                print_json(&issues)?;
            } else {
                print_beads_issues_human("Beads issues", &issues);
            }
            Ok(())
        }
        BeadsAction::Ready => {
            let issues = match BeadsRepository::open(workspace) {
                Ok(repo) => repo
                    .ready(50, 0)
                    .map_err(|error| format!("failed computing beads ready frontier: {error}"))?,
                Err(BeadsError::NotInitialized(_)) => Vec::new(),
                Err(err) => return Err(format!("failed opening beads repository: {err}")),
            };
            if json_out {
                print_json(&issues)?;
            } else {
                print_beads_issues_human("Beads ready frontier (Verus DAG verified)", &issues);
            }
            Ok(())
        }
        BeadsAction::Add {
            title,
            priority,
            actor,
        } => {
            let repo = BeadsRepository::initialize(workspace, None)
                .map_err(|error| format!("failed initializing beads repository: {error}"))?;
            let mut input = CreateIssueInput::new(title, actor);
            input.priority = Some(priority);
            let created = repo
                .create(input)
                .map_err(|error| format!("failed creating bead: {error}"))?;
            if json_out {
                print_json(&created)?;
            } else {
                print_line(&format!(
                    "✓ Created bead {} [P{}] {}",
                    created.id, created.priority, created.title
                ));
            }
            Ok(())
        }
        BeadsAction::Claim { id, actor } => {
            let repo = BeadsRepository::open(workspace)
                .map_err(|error| format!("failed opening beads repository: {error}"))?;
            let claimed = repo
                .update(UpdateIssueInput {
                    id,
                    claim: Some(true),
                    actor,
                    ..UpdateIssueInput::default()
                })
                .map_err(|error| format!("failed claiming bead: {error}"))?;
            if json_out {
                print_json(&claimed)?;
            } else {
                print_line(&format!(
                    "✓ Claimed bead {} ({}) -> {} [{}]",
                    claimed.id,
                    claimed.assignee.as_deref().unwrap_or("unassigned"),
                    claimed.title,
                    claimed.status.as_str()
                ));
            }
            Ok(())
        }
        BeadsAction::Close { id, reason } => {
            let repo = BeadsRepository::open(workspace)
                .map_err(|error| format!("failed opening beads repository: {error}"))?;
            let reason_opt = (!reason.trim().is_empty()).then_some(reason.as_str());
            let closed = repo
                .close(&[id], reason_opt)
                .map_err(|error| format!("failed closing bead: {error}"))?;
            if json_out {
                print_json(&closed)?;
            } else if let Some(issue) = closed.first() {
                print_line(&format!(
                    "✓ Closed bead {} — {}{}",
                    issue.id,
                    issue.title,
                    issue
                        .close_reason
                        .as_deref()
                        .filter(|text| !text.is_empty())
                        .map_or_default(|text| format!(" ({text})"))
                ));
            }
            Ok(())
        }
        BeadsAction::Dep { child, blocker } => {
            let repo = BeadsRepository::open(workspace)
                .map_err(|error| format!("failed opening beads repository: {error}"))?;
            let actor = user_name().unwrap_or_else(|| "cli".to_owned());
            let inserted = repo
                .dep_add(&child, &blocker, "blocks", &actor)
                .map_err(|error| {
                    format!("failed adding dependency `{child} -> {blocker}`: {error}")
                })?;
            if json_out {
                print_json(&serde_json::json!({
                    "child": child,
                    "blocker": blocker,
                    "type": "blocks",
                    "added": inserted
                }))?;
            } else if inserted {
                println!("✓ Added blocking dependency: {child} depends on {blocker}");
            } else {
                println!("◆ Dependency already present: {child} depends on {blocker}");
            }
            Ok(())
        }
    }
}
