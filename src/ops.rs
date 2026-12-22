//! Operational subcommand handlers for `oms-next`:
//! - Single durable turn execution (`run`)
//! - Listing sessions (`session list`)
//! - The administration commands that `oms-admin` shares with `oms`: signed module stores,
//!   session files and moves, the coordination daemon, and static profile builds

#![forbid(unsafe_code)]
#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "command line output"
)]

mod admin_commands;
mod session_list;

use std::{
    io::Write,
    pin::pin,
    sync::{Arc, Mutex},
    time::Duration,
};

pub use oms_admin::{
    daemon_commands::{ping as run_daemon_ping, serve as run_daemon_serve},
    session_commands::{export_v4 as run_session_export_v4, import_v4 as run_session_import_v4},
    store_commands::verify as run_store_verify,
};
use oms_admin::{
    json_output::print_json,
    terminal_text::{TerminalTextFilter, clean_terminal_text},
};
use oms_contracts::{EngineEvent, TokenUsage};
use oms_runtime::{AutoApproveTrustedChannel, DenyAllApprovalChannel};
use oms_sdk::{CancelSignal, TrustedApprovalChannel};
use serde::Serialize;

pub use self::{
    admin_commands::{
        run_build_profile, run_profile_show, run_session_import_v3, run_session_move,
        run_session_recover_move, run_store_grant, run_store_init_dev, run_store_install,
        run_store_publish_dev, run_store_revoke,
    },
    session_list::run_session_list,
};
use crate::{
    config::{OmsNextConfig, OmsResult},
    providers::ThinkingDeltaHook,
    runtime_stack::{
        RuntimeLaunchOptions, SESSION_SAVE_LIMIT, ShutdownReport, build_runtime_stack,
        scrub_with_redactor,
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

#[derive(Debug, Default)]
struct EventStreamStats {
    streamed_bytes: usize,
    lagged: bool,
    dropped_events: u64,
    streamed_text: String,
    reasoning_text: String,
    ended_with_newline: bool,
}

/// Print the text that `filter` still holds at the end of a message.
fn finish_streamed_text(filter: &mut TerminalTextFilter, stats: &mut EventStreamStats) {
    let rest = filter.finish();
    if !rest.is_empty() {
        print!("{rest}");
        stats.ended_with_newline = rest.ends_with('\n');
    }
}

/// Print notices about skipped modules to stderr, so that stdout stays pure JSON or protocol.
pub(crate) fn print_notices(notices: &[String]) {
    let mut stderr = std::io::stderr().lock();
    for notice in notices {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a closed stderr must not end the session"
        )]
        let _ = writeln!(stderr, "note: {}", clean_terminal_text(notice));
    }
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
    let built = tokio::select! {
        biased;
        message = &mut signal => return Err(message),
        built = build_runtime_stack(cfg, &opts, approval_channel, None, Some(thinking_hook)) => built,
    };
    let mut stack = built.map_err(|error| clean_terminal_text(&String::from(error)))?;
    print_notices(&stack.skipped_notices);

    let mut event_rx = stack.coordinator.subscribe_events();
    let stream_human = !json_out;
    let event_task = tokio::spawn(async move {
        let mut stats = EventStreamStats::default();
        let mut text_filter = TerminalTextFilter::default();
        loop {
            match event_rx.recv().await {
                Ok(EngineEvent::AssistantTextDelta { delta, .. }) => {
                    if stream_human && !delta.is_empty() {
                        let clean = text_filter.push(&delta);
                        print!("{clean}");
                        #[expect(
                            clippy::let_underscore_must_use,
                            reason = "best-effort flush of live streamed text"
                        )]
                        let _ = std::io::stdout().flush();
                        stats.streamed_bytes = stats.streamed_bytes.saturating_add(delta.len());
                        stats.streamed_text.push_str(&delta);
                        if !clean.is_empty() {
                            stats.ended_with_newline = clean.ends_with('\n');
                        }
                    }
                }
                Ok(EngineEvent::AssistantReasoningDelta { delta, .. }) => {
                    if !delta.is_empty() {
                        stats.reasoning_text.push_str(&delta);
                    }
                }
                Ok(EngineEvent::ToolCallStatus {
                    logical_call_id,
                    tool_name,
                    state,
                    ..
                }) => {
                    // The message before a tool call is complete.
                    finish_streamed_text(&mut text_filter, &mut stats);
                    if stream_human {
                        eprintln!(
                            "[tool #{}: {} -> {:?}]",
                            logical_call_id.as_u64(),
                            clean_terminal_text(&tool_name),
                            state
                        );
                    }
                }
                Ok(EngineEvent::ToolProgress(upd)) => {
                    if stream_human {
                        eprintln!(
                            "[tool #{} progress] {}",
                            upd.logical_call_id.as_u64(),
                            clean_terminal_text(&upd.message)
                        );
                    }
                }
                Ok(EngineEvent::ToolCallFinished { result, .. }) => {
                    if stream_human {
                        eprintln!(
                            "[tool #{} ({}) finished]",
                            result.logical_call_id.as_u64(),
                            clean_terminal_text(&result.tool_name)
                        );
                    }
                }
                Ok(EngineEvent::TurnFailed { code, message, .. }) => {
                    finish_streamed_text(&mut text_filter, &mut stats);
                    if stream_human {
                        if stats.streamed_bytes > 0 && !stats.ended_with_newline {
                            println!();
                            stats.ended_with_newline = true;
                        }
                        eprintln!(
                            "[turn_failed:{}] {}",
                            clean_terminal_text(&code),
                            clean_terminal_text(&message)
                        );
                    }
                }
                Ok(EngineEvent::Warning { code, message }) => {
                    if stream_human {
                        eprintln!(
                            "[warning:{}] {}",
                            clean_terminal_text(&code),
                            clean_terminal_text(&message)
                        );
                    }
                }
                Ok(EngineEvent::Error { code, message }) => {
                    if stream_human {
                        eprintln!(
                            "[error:{}] {}",
                            clean_terminal_text(&code),
                            clean_terminal_text(&message)
                        );
                    }
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    stats.lagged = true;
                    stats.dropped_events = stats.dropped_events.saturating_add(skipped);
                    if stream_human {
                        eprintln!(
                            "[warning:event_stream_lagged] dropped {skipped} event(s); final output will be reconciled"
                        );
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
        finish_streamed_text(&mut text_filter, &mut stats);
        if stream_human && stats.streamed_bytes > 0 && !stats.ended_with_newline {
            println!();
        }
        stats
    });

    let (cancel_tx, cancel_signal) = CancelSignal::channel();
    let turn_end;
    {
        let mut turn = pin!(
            stack
                .coordinator
                .run_turn_cancellable(prompt, cancel_signal)
        );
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
    let stream_stats = event_task.await.unwrap_or_default();

    for error in &shutdown_report.errors {
        let scrubbed = scrub_with_redactor(&redactor, error);
        eprintln!("[warning:shutdown] {}", clean_terminal_text(&scrubbed));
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
        let event_reasoning = scrub_with_redactor(&redactor, stream_stats.reasoning_text.trim());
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
        if stream_stats.streamed_bytes == 0 {
            if !final_text.is_empty() {
                println!("{}", clean_terminal_text(&final_text));
            }
        } else if stream_stats.lagged
            && !final_text.is_empty()
            && final_text != stream_stats.streamed_text
        {
            eprintln!(
                "[warning:stream_reconciled] event stream lagged ({} dropped; streamed {} of {} bytes); emitting reconciled final output:",
                stream_stats.dropped_events,
                stream_stats.streamed_bytes,
                final_text.len()
            );
            println!("{}", clean_terminal_text(&final_text));
        }
        if let Some(thought) = thinking_summary.as_deref().map(clean_terminal_text) {
            let preview: String = thought.chars().take(400).collect();
            let suffix = if thought.chars().count() > 400 {
                "…"
            } else {
                ""
            };
            eprintln!("[thinking] {preview}{suffix}");
        }
    }

    Ok(())
}
