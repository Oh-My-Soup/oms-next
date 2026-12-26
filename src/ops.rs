//! Operational subcommand handlers for `oms-next`:
//! - Single durable turn execution (`run`)
//! - Listing sessions (`session list`)
//! - The administration commands that `oms-admin` shares with `oms`: signed module stores,
//!   session files and moves, the coordination daemon, and static profile builds

#![forbid(unsafe_code)]

mod admin_commands;
mod session_list;
mod store_lifecycle;
mod turn_printer;

use std::{
    io::{self, Write},
    pin::pin,
    sync::{Arc, Mutex},
    time::Duration,
};

pub use oms_admin::{
    daemon_commands::{ping as run_daemon_ping, serve as run_daemon_serve},
    session_commands::{export_v4 as run_session_export_v4, import_v4 as run_session_import_v4},
    store_commands::verify as run_store_verify,
};
use oms_admin::{json_output::print_json, terminal_text::clean_terminal_text};
use oms_contracts::TokenUsage;
use oms_runtime::{AutoApproveTrustedChannel, DenyAllApprovalChannel};
use oms_sdk::{CancelSignal, TrustedApprovalChannel};
use serde::Serialize;
use tokio::sync::broadcast::error::RecvError;

use self::turn_printer::TurnPrinter;
pub use self::{
    admin_commands::{
        run_build_compute_tcb_digest, run_build_operational_profile, run_build_profile,
        run_daemon_serve_with_options, run_gc_cmd, run_profile_show, run_project_move, run_ps_list,
        run_ps_logs, run_ps_stop, run_session_import_v3, run_session_lease, run_session_move,
        run_session_pack, run_session_recover_move, run_session_unpack, run_store_grant,
        run_store_import_marketplace, run_store_init_dev, run_store_install, run_store_install_oci,
        run_store_install_tuf, run_store_publish_dev, run_store_publish_tuf, run_store_revoke,
    },
    session_list::run_session_list,
    store_lifecycle::{run_store_discover, run_store_uninstall, run_store_upgrade},
};
use crate::{
    config::{OmsNextConfig, OmsResult},
    providers::ThinkingDeltaHook,
    runtime_stack::{
        Client, MeshKeeper, RuntimeLaunchOptions, SESSION_SAVE_LIMIT, ShutdownReport, StackRole,
        build_runtime_stack, scrub_with_redactor,
    },
    termination::{CANCELLED_TURN_LIMIT, interrupted},
};

/// Longest wait for the tools of the session to stop after a signal.
const CANCELLED_TOOLS_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Serialize)]
struct RunTurnOutput {
    session_id: u64,
    branch_id: u64,
    provider: String,
    model: String,
    final_text: String,
    finish_reason: String,
    steps_executed: usize,
    usage: TokenUsage,
    active_tools: Vec<String>,
}

/// Print notices about skipped modules to stderr, so that stdout stays pure JSON or protocol.
pub(crate) fn print_notices(notices: &[String]) {
    for notice in notices {
        print_to_stderr(&format!("note: {}", clean_terminal_text(notice)));
    }
}

#[expect(
    clippy::let_underscore_must_use,
    reason = "a closed stderr must not end the session"
)]
fn print_to_stderr(line: &str) {
    let _ = writeln!(io::stderr(), "{line}");
}

/// Execute a single durable turn via `build_runtime_stack`, streaming live text deltas to stdout.
///
/// SIGINT, SIGTERM and SIGHUP cancel the turn, so that the session records how it ended. A second
/// signal ends the turn at once.
pub async fn run_single_turn(
    cfg: &OmsNextConfig,
    opts: RuntimeLaunchOptions,
    prompt: &str,
    json_out: bool,
) -> OmsResult<()> {
    let thinking_buf: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let thinking_acc = Arc::clone(&thinking_buf);
    let thinking_hook: ThinkingDeltaHook = Arc::new(move |delta: &str| {
        if delta.is_empty() {
            return;
        }
        if let Ok(mut guard) = thinking_acc.lock() {
            guard.push_str(delta);
        }
    });

    // With `--yolo` only a restricted path still asks, and nobody can answer here.
    let approval_channel: Arc<dyn TrustedApprovalChannel> = if opts.auto_approve {
        Arc::new(AutoApproveTrustedChannel)
    } else {
        Arc::new(DenyAllApprovalChannel::default())
    };

    let mut signal = pin!(interrupted());
    let keeper = MeshKeeper::default();
    let building = build_runtime_stack(
        cfg,
        &opts,
        approval_channel,
        None,
        Some(thinking_hook),
        StackRole::Main(&keeper, Client::SingleTurn),
    );
    let built = tokio::select! {
        biased;
        message = &mut signal => return Err(message),
        built = building => built,
    };
    let mut stack = built.map_err(|error| clean_terminal_text(&String::from(error)))?;
    print_notices(&stack.skipped_notices);

    let mut event_rx = stack.coordinator.subscribe_events();
    let event_task = tokio::spawn(async move {
        let mut printer = TurnPrinter::new(io::stdout(), io::stderr(), !json_out);
        loop {
            match event_rx.recv().await {
                Ok(event) => printer.show(event),
                Err(RecvError::Lagged(skipped)) => printer.show_lag(skipped),
                Err(RecvError::Closed) => break,
            }
        }
        printer.end_line();
        printer
    });

    let (cancel_tx, cancel_signal) = CancelSignal::channel();
    let turn_end;
    {
        let mut turn = pin!(stack.run_turn(prompt, cancel_signal));
        turn_end = tokio::select! {
            biased;
            message = &mut signal => {
                cancel_tx.send_replace(true);
                // A tool that ignores its cancel signal for too long is dropped, which kills its
                // processes.
                tokio::select! {
                    biased;
                    _ = &mut turn => {}
                    _ = interrupted() => {}
                    () = tokio::time::sleep(CANCELLED_TURN_LIMIT) => {}
                }
                Err(message)
            }
            result = &mut turn => Ok(result),
        };
    }
    let mut shutdown_report = ShutdownReport::default();
    let is_shut_down = if turn_end.is_ok() {
        tokio::select! {
            biased;
            _ = &mut signal => false,
            () = stack.shut_down(&mut shutdown_report) => true,
        }
    } else {
        tokio::time::timeout(
            SESSION_SAVE_LIMIT + CANCELLED_TOOLS_TIMEOUT,
            stack.shut_down(&mut shutdown_report),
        )
        .await
        .is_ok()
    };
    if !is_shut_down {
        shutdown_report
            .errors
            .push("the session ended before all of its tools had stopped".to_owned());
    }

    let session_id = stack.session_id.as_u64();
    let branch_id = stack.branch_id.as_u64();
    let provider_name = stack.provider_spec.provider_id.clone();
    let model_id = stack.provider_spec.model_id.clone();
    let active_tools = stack.active_tool_ids.clone();
    let redactor = stack.redactor.clone();

    drop(stack);
    let printer = event_task
        .await
        .map_err(|error| format!("the output of the turn stopped: {error}"))?;

    for error in &shutdown_report.errors {
        let scrubbed = scrub_with_redactor(&redactor, error);
        print_to_stderr(&format!(
            "[warning:shutdown] {}",
            clean_terminal_text(&scrubbed)
        ));
    }
    if let Some(notice) = shutdown_report
        .observer_losses
        .and_then(|report| report.notice())
    {
        print_notices(&[notice]);
    }

    let summary = turn_end?.map_err(|error| {
        let raw = format!("turn execution failed: {error}");
        clean_terminal_text(&scrub_with_redactor(&redactor, &raw))
    })?;

    let final_text = scrub_with_redactor(&redactor, &summary.final_text);
    let thinking_summary = {
        let event_reasoning = scrub_with_redactor(&redactor, printer.reasoning_text().trim());
        if event_reasoning.is_empty() {
            thinking_buf
                .lock()
                .ok()
                .map(|raw| scrub_with_redactor(&redactor, raw.trim()))
                .filter(|text| !text.is_empty())
        } else {
            Some(event_reasoning)
        }
    };

    if json_out {
        let out = RunTurnOutput {
            session_id,
            branch_id,
            provider: provider_name,
            model: model_id,
            final_text,
            finish_reason: format!("{:?}", summary.finish_reason),
            steps_executed: summary.steps_executed,
            usage: summary.usage,
            active_tools,
        };
        print_json(&out)?;
    } else {
        printer.finish(&final_text, thinking_summary.as_deref())?;
    }

    Ok(())
}
