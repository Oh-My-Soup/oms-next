//! Slash commands that only report: tools, memory, Beads, Board, health and status.

use oms_contracts::ExecutionContextScope;
use oms_frontend_tui::NoticeLevel;
use serde_json::Value;

use super::{
    LEAN_CORE_MODEL_LABEL, OFFLINE_MODEL_LABEL, TuiWorkerState,
    commands::active_mode,
    notices::{collapse_single_line, send_multiline_notice, send_notice},
};
use crate::{
    config::resolve_workspace_policy,
    doctor::TOTAL_VERUS_PROOFS,
    inspection::{
        BeadsSummaryReport, BoardSummaryReport, MemoryInspectionReport, inspect_beads_summary,
        inspect_board_summary, query_memory_status_and_recall,
    },
    modules::{ModuleSlot, all_module_entries, compiled_module_features},
    providers::discover_provider_statuses,
    runtime_stack::ActiveRuntimeStack,
};

pub(super) async fn handle_tools_command(state: &TuiWorkerState) {
    let active_tools = match &state.active {
        Some(live) => {
            if live.stack.active_tool_ids.is_empty() {
                "Active tools (0): none".to_owned()
            } else {
                format!(
                    "Active tools ({}): {}",
                    live.stack.active_tool_ids.len(),
                    live.stack.active_tool_ids.join(", ")
                )
            }
        }
        None => "Active tools: none (no live runtime stack)".to_owned(),
    };
    send_notice(
        &state.update_tx,
        NoticeLevel::Warning,
        "TOOLS",
        &active_tools,
    )
    .await;

    let tool_entries: Vec<_> = all_module_entries()
        .into_iter()
        .filter(|entry| entry.slot == ModuleSlot::Tool)
        .collect();
    let compiled: Vec<&str> = tool_entries
        .iter()
        .filter(|entry| entry.compiled)
        .map(|entry| entry.short_name)
        .collect();
    let dynamic_only: Vec<&str> = tool_entries
        .iter()
        .filter(|entry| !entry.compiled)
        .filter_map(|entry| entry.store_module_id)
        .collect();

    send_notice(
        &state.update_tx,
        NoticeLevel::Warning,
        "TOOLS",
        &format!(
            "Compiled static ({}/{}): {}",
            compiled.len(),
            tool_entries.len(),
            if compiled.is_empty() {
                "none".to_owned()
            } else {
                compiled.join(", ")
            }
        ),
    )
    .await;

    if !dynamic_only.is_empty() {
        send_notice(
            &state.update_tx,
            NoticeLevel::Warning,
            "TOOLS",
            &format!(
                "Store-loadable without recompile: {}",
                dynamic_only.join(", ")
            ),
        )
        .await;
    }

    if let Some(live) = &state.active {
        if !live.stack.skipped_notices.is_empty() {
            send_notice(
                &state.update_tx,
                NoticeLevel::Warning,
                "TOOLS",
                &format!("Notices: {}", live.stack.skipped_notices.join(" · ")),
            )
            .await;
        }
    }
}

pub(super) async fn handle_memory_command(state: &TuiWorkerState, arg: &str) {
    let mem_choice = state.opts.memory_override.unwrap_or(state.cfg.memory);
    let query = (!arg.is_empty()).then_some(arg);
    let scope = state.active.as_ref().map_or_else(
        || {
            resolve_workspace_policy(
                &state.opts.workspace,
                &state.opts.data_dir,
                state.opts.explicit_data_dir,
            )
            .map_or(ExecutionContextScope::UserGlobal, |(scope, _)| scope)
        },
        |live| live.stack.coordinator.context_scope().clone(),
    );

    match query_memory_status_and_recall(&state.opts.data_dir, mem_choice, &scope, query, 5) {
        Ok(report) => {
            for line in format_memory_report(&report, query) {
                send_notice(&state.update_tx, NoticeLevel::Warning, "MEMORY", &line).await;
            }
        }
        Err(err) => {
            send_notice(&state.update_tx, NoticeLevel::Warning, "MEMORY", &err).await;
        }
    }
}

pub(super) async fn handle_beads_command(state: &TuiWorkerState) {
    match inspect_beads_summary(&state.opts.workspace) {
        Ok(report) => {
            if !report.compiled {
                if let Some(hint) = report.hint {
                    send_multiline_notice(&state.update_tx, NoticeLevel::Warning, "BEADS", &hint)
                        .await;
                    return;
                }
            }
            for line in format_beads_report(&report) {
                send_notice(&state.update_tx, NoticeLevel::Warning, "BEADS", &line).await;
            }
        }
        Err(err) => {
            send_notice(&state.update_tx, NoticeLevel::Warning, "BEADS", &err).await;
        }
    }
}

pub(super) async fn handle_board_command(state: &TuiWorkerState) {
    match inspect_board_summary(&state.opts.data_dir) {
        Ok(report) => {
            if !report.compiled {
                if let Some(hint) = report.hint {
                    send_multiline_notice(&state.update_tx, NoticeLevel::Warning, "BOARD", &hint)
                        .await;
                    return;
                }
            }
            for line in format_board_report(&report) {
                send_notice(&state.update_tx, NoticeLevel::Warning, "BOARD", &line).await;
            }
        }
        Err(err) => {
            send_notice(&state.update_tx, NoticeLevel::Warning, "BOARD", &err).await;
        }
    }
}

/// The observer and, if it has a server, how many events never got there.
fn observer_summary(stack: &ActiveRuntimeStack) -> String {
    match stack.observer_losses() {
        Some(losses) => format!("{}, {losses}", stack.observer_label),
        None => stack.observer_label.clone(),
    }
}

fn format_kernel_summary(
    linked_kernels: usize,
    compiled_modules: usize,
    total_modules: usize,
) -> String {
    format!(
        "Verus Kernels: 8 ecosystem kernels ({TOTAL_VERUS_PROOFS} proofs; {linked_kernels} linked in this binary) · Modules: {compiled_modules}/{total_modules} compiled"
    )
}

pub(super) async fn handle_doctor_command(state: &TuiWorkerState) {
    let entries = all_module_entries();
    let compiled = compiled_module_features();
    let statuses = discover_provider_statuses(state.opts.oms_agent_dir.as_deref());
    let ready_providers = statuses
        .iter()
        .filter(|status| status.compiled && status.configured)
        .count();

    let linked_kernels = 4usize
        + usize::from(cfg!(feature = "tool-board")) * 2
        + usize::from(cfg!(feature = "memory-mnemopi"))
        + usize::from(cfg!(feature = "middleware-core") || cfg!(feature = "tool-desktop"));

    send_notice(
        &state.update_tx,
        NoticeLevel::Warning,
        "DOCTOR",
        &format_kernel_summary(linked_kernels, compiled.len(), entries.len()),
    )
    .await;

    let (prov_info, tools_info, mem_obs_info, sess_info) = match &state.active {
        Some(live) => (
            format!(
                "{} ({}/{})",
                live.stack.provider_spec.display_name,
                live.stack.provider_spec.provider_id,
                live.stack.provider_spec.model_id
            ),
            format!("{} active", live.stack.active_tool_ids.len()),
            format!(
                "memory={} · observer={} · mode={}",
                live.stack.memory_label,
                observer_summary(&live.stack),
                live.stack.mode.as_str()
            ),
            format!(
                "session=#{} · branch=#{} · rev={}",
                live.stack.session_id.as_u64(),
                live.stack.branch_id.as_u64(),
                live.stack.coordinator.observed_rev()
            ),
        ),
        None => (
            format!(
                "none ({})",
                if state.offline {
                    OFFLINE_MODEL_LABEL
                } else {
                    "lean core"
                }
            ),
            "0 active".to_owned(),
            format!(
                "memory={} · observer={} · mode={}",
                state
                    .opts
                    .memory_override
                    .unwrap_or(state.cfg.memory)
                    .as_str(),
                state
                    .opts
                    .observer_override
                    .unwrap_or(state.cfg.observer)
                    .as_str(),
                active_mode(state).as_str()
            ),
            "session=none".to_owned(),
        ),
    };

    send_notice(
        &state.update_tx,
        NoticeLevel::Warning,
        "DOCTOR",
        &format!("Provider: {prov_info} ({ready_providers}/9 ready) · Tools: {tools_info}"),
    )
    .await;

    send_notice(
        &state.update_tx,
        NoticeLevel::Warning,
        "DOCTOR",
        &format!("{mem_obs_info} · {sess_info}"),
    )
    .await;
}

pub(super) async fn handle_status_command(state: &TuiWorkerState) {
    let goal_part = state
        .opts
        .goal_override
        .as_deref()
        .map_or_default(|goal| format!(" · goal={goal}"));

    let summary = match &state.active {
        Some(live) => format!(
            "Session #{} (branch #{}, lease #{}) · {} ({}/{}) · effort={} · mode={} · memory={} · observer={} · tools={}{}",
            live.stack.session_id.as_u64(),
            live.stack.branch_id.as_u64(),
            live.stack.coordinator.writer_lease_epoch().as_u64(),
            live.stack.provider_spec.display_name,
            live.stack.provider_spec.provider_id,
            live.stack.provider_spec.model_id,
            state.current_effort.as_str(),
            live.stack.mode.as_str(),
            live.stack.memory_label,
            observer_summary(&live.stack),
            live.stack.active_tool_ids.len(),
            goal_part
        ),
        None => format!(
            "No live session ({}) · effort={} · mode={} · workspace={} · data_dir={}{}",
            if state.offline {
                OFFLINE_MODEL_LABEL
            } else {
                LEAN_CORE_MODEL_LABEL
            },
            state.current_effort.as_str(),
            active_mode(state).as_str(),
            state.opts.workspace.display(),
            state.opts.data_dir.display(),
            goal_part
        ),
    };

    send_notice(&state.update_tx, NoticeLevel::Warning, "STATUS", &summary).await;
}

fn format_memory_report(report: &MemoryInspectionReport, query: Option<&str>) -> Vec<String> {
    let mut lines = Vec::new();
    let status = if !report.compiled {
        "not compiled"
    } else if report.initialized {
        "initialized"
    } else {
        "uninitialized"
    };

    let mut header = format!(
        "backend={} · status={status} · scope={} · entries={}",
        report.backend, report.scope_label, report.entry_count
    );
    if report.notes_count > 0 {
        header.push_str(" · notes=");
        header.push_str(&report.notes_count.to_string());
    }
    if report.fts_total_count > 0 {
        header.push_str(" · fts_total=");
        header.push_str(&report.fts_total_count.to_string());
    }
    if let Some(path) = &report.db_path {
        header.push_str(" · db=");
        header.push_str(path);
    }
    if let Some(text) = query {
        header.push_str(" · query=\"");
        header.push_str(text);
        header.push('"');
    }
    lines.push(header);

    if let Some(hint) = &report.hint {
        lines.push(collapse_single_line(hint));
    }

    if report.hits.is_empty() {
        if query.is_some() {
            lines.push("No memory matches found in active scope.".to_owned());
        }
    } else {
        for (idx, item) in report.hits.iter().take(5).enumerate() {
            let text = item
                .get("content")
                .or_else(|| item.get("summary"))
                .or_else(|| item.get("text"))
                .and_then(Value::as_str)
                .map_or_else(|| item.to_string(), collapse_single_line);
            let preview: String = text.chars().take(120).collect();
            if let Some(key) = item.get("key").and_then(Value::as_str) {
                lines.push(format!("[{}] {key}: {preview}", idx + 1));
            } else {
                lines.push(format!("[{}] {preview}", idx + 1));
            }
        }
    }

    lines
}

fn format_beads_report(report: &BeadsSummaryReport) -> Vec<String> {
    let mut lines = Vec::new();
    if !report.initialized {
        lines.push(report.hint.as_deref().map_or_else(
            || "Beads DAG not initialized in workspace yet.".to_owned(),
            collapse_single_line,
        ));
        return lines;
    }

    lines.push(format!(
        "Beads DAG · ready={} · open={} · in_progress={} · blocked={} · closed={} · total={}",
        report.ready_count,
        report.open,
        report.in_progress,
        report.blocked,
        report.closed,
        report.total
    ));

    for item in report.ready_preview.iter().take(5) {
        if let Some(summary) = item.as_str() {
            lines.push(format!("• {summary}"));
        } else {
            let id = item.get("id").and_then(Value::as_str).unwrap_or("bead");
            let title = item.get("title").and_then(Value::as_str).unwrap_or("");
            let status = item
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("ready");
            lines.push(format!("• [{id}] ({status}) {title}"));
        }
    }

    lines
}

fn format_board_report(report: &BoardSummaryReport) -> Vec<String> {
    if !report.initialized {
        return vec![report.hint.as_deref().map_or_else(
            || format!("Governed Board not initialized yet ({}).", report.db_path),
            collapse_single_line,
        )];
    }

    vec![format!(
        "Board · halted={} · watermark={} · active_dibs={} · threads={} · posts={} · db={}",
        report.halted,
        report.watermark_clock,
        report.active_dibs_count,
        report.thread_count,
        report.post_count,
        report.db_path
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_notice_uses_the_same_proof_total_as_the_doctor_command() {
        assert_eq!(
            format_kernel_summary(4, 1, 24),
            format!(
                "Verus Kernels: 8 ecosystem kernels ({TOTAL_VERUS_PROOFS} proofs; 4 linked in this binary) · Modules: 1/24 compiled"
            )
        );
    }
}
