//! Slash commands that only report: tools, memory, Beads, Board, health and status.

use oms_contracts::ExecutionContextScope;
use serde_json::Value;

use super::{
    TuiWorkerState,
    model_commands::model_name,
    ui::{excerpt, grouped, single_line},
};
use crate::{
    config::{MemoryBackendChoice, resolve_workspace_policy},
    doctor::verus_line,
    inspection::{
        BeadsSummaryReport, BoardSummaryReport, MemoryInspectionReport, inspect_beads_summary,
        inspect_board_summary, query_memory_status_and_recall,
    },
    modules::{ModuleSlot, all_module_entries, compiled_module_features},
    providers::{ProviderKind, discover_provider_statuses_in},
    runtime_stack::ActiveRuntimeStack,
};

/// Most entries that a memory search or the list of ready tasks shows.
const MAX_ENTRIES: usize = 5;
/// Longest part of a memory entry that is shown, in characters.
const ENTRY_CHARS: usize = 120;

pub(super) async fn handle_tools_command(state: &TuiWorkerState) {
    let mut lines = Vec::new();
    match &state.active {
        Some(live) if live.stack.active_tool_ids.is_empty() => {
            lines.push("The agent has no tools.".to_owned());
        }
        Some(live) => lines.push(format!(
            "The agent has {} tools: {}",
            live.stack.active_tool_ids.len(),
            live.stack.active_tool_ids.join(", ")
        )),
        None => lines.push("No model is running, so no tools are in use.".to_owned()),
    }

    let packs: Vec<_> = all_module_entries()
        .into_iter()
        .filter(|entry| entry.slot == ModuleSlot::Tool)
        .collect();
    let (compiled, others): (Vec<_>, Vec<_>) = packs.iter().partition(|entry| entry.compiled);
    let names: Vec<&str> = compiled.iter().map(|entry| entry.short_name).collect();
    lines.push(format!(
        "Packs in this build ({} of {}): {}",
        compiled.len(),
        packs.len(),
        if names.is_empty() {
            "none".to_owned()
        } else {
            names.join(", ")
        }
    ));
    let from_store: Vec<&str> = others
        .iter()
        .filter_map(|entry| entry.store_module_id)
        .collect();
    if !from_store.is_empty() {
        lines.push(format!(
            "Can be loaded from a store: {}",
            from_store.join(", ")
        ));
    }
    state.ui.info("TOOLS", lines.join("\n")).await;

    if let Some(live) = &state.active {
        if !live.stack.skipped_notices.is_empty() {
            state
                .ui
                .warning("TOOLS", live.stack.skipped_notices.join("\n"))
                .await;
        }
    }
}

pub(super) async fn handle_memory_command(state: &TuiWorkerState, arg: &str) {
    let backend = state.opts.memory_override.unwrap_or(state.cfg.memory);
    if backend == MemoryBackendChoice::Off {
        let text = "Memory is off. `/settings memory local` turns it on.";
        state.ui.info("MEMORY", text).await;
        return;
    }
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

    match query_memory_status_and_recall(&state.opts.data_dir, backend, &scope, query, MAX_ENTRIES)
    {
        Ok(report) => {
            let text = format_memory_report(&report, query).join("\n");
            state.ui.info("MEMORY", text).await;
        }
        Err(problem) => state.ui.error("MEMORY", problem).await,
    }
}

pub(super) async fn handle_beads_command(state: &TuiWorkerState) {
    match inspect_beads_summary(&state.opts.workspace) {
        Ok(report) => match &report.hint {
            Some(hint) if !report.compiled => state.ui.warning("BEADS", hint.clone()).await,
            _ => {
                let text = format_beads_report(&report).join("\n");
                state.ui.info("BEADS", text).await;
            }
        },
        Err(problem) => state.ui.error("BEADS", problem).await,
    }
}

pub(super) async fn handle_board_command(state: &TuiWorkerState) {
    match inspect_board_summary(&state.opts.data_dir) {
        Ok(report) => match &report.hint {
            Some(hint) if !report.compiled => state.ui.warning("BOARD", hint.clone()).await,
            _ => state.ui.info("BOARD", format_board_report(&report)).await,
        },
        Err(problem) => state.ui.error("BOARD", problem).await,
    }
}

/// The observer and, if it has a server, how many events never got there.
pub(super) fn observer_summary(stack: &ActiveRuntimeStack) -> String {
    match stack.observer_losses() {
        Some(losses) => format!("{}, {losses}", stack.observer_label),
        None => stack.observer_label.clone(),
    }
}

pub(super) async fn handle_doctor_command(state: &TuiWorkerState) {
    let ready_providers = discover_provider_statuses_in(
        state.opts.oms_agent_dir.as_deref(),
        Some(&state.opts.data_dir),
    )
    .iter()
    .filter(|status| status.compiled && status.configured)
    .count();
    let mut lines = vec![
        format!("oms-next {}", env!("CARGO_PKG_VERSION")),
        format!("  Kernels    {}", verus_line()),
        format!(
            "  Modules    {} of {} in this build",
            compiled_module_features().len(),
            all_module_entries().len()
        ),
        format!(
            "  Providers  {ready_providers} of {} have credentials",
            ProviderKind::ALL.len()
        ),
        format!("  Model      {}", model_text(state)),
    ];
    lines.extend(runtime_lines(state));
    lines.push(match &state.active {
        Some(live) => format!(
            "  Session    #{} · branch {} · revision {}",
            live.stack.session_id.as_u64(),
            live.stack.branch_id.as_u64(),
            live.stack.coordinator.observed_rev()
        ),
        None => "  Session    none is running".to_owned(),
    });
    lines.push("More: `oms-next doctor` in a shell, and `/security` here.".to_owned());
    state.ui.info("DOCTOR", lines.join("\n")).await;
}

fn model_text(state: &TuiWorkerState) -> String {
    match &state.active {
        Some(live) => model_name(&live.stack.provider_spec),
        None => format!("none ({})", state.idle_label()),
    }
}

/// Mode, tools, memory and observer, each on its own line.
fn runtime_lines(state: &TuiWorkerState) -> [String; 4] {
    let (tools, memory, observer) = match &state.active {
        Some(live) => (
            live.stack.active_tool_ids.len(),
            live.stack.memory_label.clone(),
            observer_summary(&live.stack),
        ),
        None => (
            0,
            state
                .opts
                .memory_override
                .unwrap_or(state.cfg.memory)
                .as_str()
                .to_owned(),
            state
                .opts
                .observer_override
                .unwrap_or(state.cfg.observer)
                .as_str()
                .to_owned(),
        ),
    };
    [
        format!("  Mode       {}", state.mode().as_str()),
        format!("  Tools      {tools}"),
        format!("  Memory     {memory}"),
        format!("  Observer   {observer}"),
    ]
}

pub(super) async fn handle_status_command(state: &TuiWorkerState) {
    let mut lines = vec![
        format!("Model: {}", model_text(state)),
        format!("  Effort     {}", state.current_effort.as_str()),
    ];
    lines.extend(runtime_lines(state));
    lines.push(format!("  Approvals  {}", state.approval_text()));
    if let Some(goal) = &state.opts.goal_override {
        lines.push(format!("  Goal       {goal}"));
    }
    lines.push(format!("  Session    {}", state.session_name()));
    lines.push(format!("  Workspace  {}", state.opts.workspace.display()));
    lines.push(format!("  Data       {}", state.opts.data_dir.display()));
    state.ui.info("STATUS", lines.join("\n")).await;
}

fn format_memory_report(report: &MemoryInspectionReport, query: Option<&str>) -> Vec<String> {
    let status = if !report.compiled {
        "not in this build"
    } else if report.initialized {
        "in use"
    } else {
        "nothing saved yet"
    };
    let mut lines = vec![
        format!("Memory: {} ({status})", report.backend),
        format!(
            "Scope: {} · entries: {}",
            report.scope_label,
            grouped(report.entry_count)
        ),
    ];
    if let Some(path) = &report.db_path {
        lines.push(format!("Database: {path}"));
    }
    if let Some(hint) = &report.hint {
        lines.push(single_line(hint));
    }

    let Some(query) = query else {
        lines.push("Search it with `/memory <words>`.".to_owned());
        return lines;
    };
    if report.hits.is_empty() {
        lines.push(format!("Nothing was found for `{query}`."));
        return lines;
    }
    lines.push(format!("Found for `{query}`:"));
    lines.extend(report.hits.iter().take(MAX_ENTRIES).map(|item| {
        let text = ["content", "summary", "text"]
            .iter()
            .find_map(|field| item.get(field).and_then(Value::as_str))
            .map_or_else(|| item.to_string(), str::to_owned);
        let text = excerpt(&text, ENTRY_CHARS);
        match item.get("key").and_then(Value::as_str) {
            Some(key) => format!("  • {key}: {text}"),
            None => format!("  • {text}"),
        }
    }));
    lines
}

fn format_beads_report(report: &BeadsSummaryReport) -> Vec<String> {
    if !report.initialized {
        return vec![report.hint.as_deref().map_or_else(
            || "This workspace has no tasks yet. Add one with `oms-next beads add`.".to_owned(),
            single_line,
        )];
    }
    let mut lines = vec![format!(
        "Tasks: {} ready, {} open, {} in progress, {} blocked, {} closed, {} in total",
        report.ready_count,
        report.open,
        report.in_progress,
        report.blocked,
        report.closed,
        report.total
    )];
    lines.extend(report.ready_preview.iter().take(MAX_ENTRIES).map(|item| {
        if let Some(summary) = item.as_str() {
            return format!("  • {summary}");
        }
        let text_of = |field: &str| item.get(field).and_then(Value::as_str);
        format!(
            "  • {} ({}) {}",
            text_of("id").unwrap_or("task"),
            text_of("status").unwrap_or("ready"),
            text_of("title").unwrap_or_default()
        )
    }));
    lines
}

fn format_board_report(report: &BoardSummaryReport) -> String {
    if !report.initialized {
        return report.hint.as_deref().map_or_else(
            || format!("The board has no posts yet ({}).", report.db_path),
            single_line,
        );
    }
    format!(
        "Board: {}\nThreads: {} · posts: {} · active dibs: {} · clock: {}\nDatabase: {}",
        if report.halted { "halted" } else { "open" },
        report.thread_count,
        report.post_count,
        report.active_dibs_count,
        report.watermark_clock,
        report.db_path
    )
}
