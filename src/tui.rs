//! 1:1 `oh-my-soup` interactive graphical TUI frontend for `oms-next`
//! (`#[cfg(feature = "frontend-tui")]`).
//!
//! Launches cleanly in both full-featured builds and ultra-lean core-only builds
//! (default = `["frontend-tui"]`), supporting live provider/model/mode hot-swapping,
//! R16 physically separated trusted approvals, streaming thinking/telemetry updates,
//! persistent UI preferences, and graceful confined tool teardown.

#![forbid(unsafe_code)]

use crate::config::{
    detect_git_status, ExecutionModeChoice, OmsNextConfig, OmsResult,
};
use crate::modules::{
    all_module_entries, compiled_module_features, format_enable_hint, ModuleSlot,
};
use crate::providers::{
    discover_provider_statuses, parse_model_target, ProviderKind, ThinkingDeltaHook,
};
use crate::runtime_stack::{
    build_runtime_stack, inspect_beads_summary, query_memory_status_and_recall,
    scrub_with_redactor, ActiveRuntimeStack, RuntimeLaunchOptions,
};
use oms_contracts::{BranchId, EngineEvent, LeaseEpoch, SessionId, TurnId};
use oms_frontend_tui::{
    ComposerShapeId, InteractiveRuntimeUpdate, InteractiveTuiSession, NoticeLevel, OmsTheme,
    ThinkingEffort, TrustedTuiApprovalChannel, UiChromeConfig,
};
use oms_runtime::{AutoApproveTrustedChannel, DEFAULT_EVENT_CHANNEL_CAPACITY};
use oms_sdk::TrustedApprovalChannel;
use oms_security_runtime::StreamingLiteralRedactor;
use serde_json::Value;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, watch};

const LEAN_CORE_MODEL_LABEL: &str = "lean core (run /provider or oms-next init)";
const OFFLINE_MODEL_LABEL: &str = "offline";
const DEFAULT_CONTEXT_WINDOW_TOKENS: u64 = 131_072;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

struct LiveStackHandle {
    stack: ActiveRuntimeStack,
    event_forwarder: tokio::task::JoinHandle<()>,
    streamed_chars: Arc<AtomicU64>,
}

struct TuiWorkerState {
    cfg: OmsNextConfig,
    opts: RuntimeLaunchOptions,
    approval_impl: Arc<dyn TrustedApprovalChannel>,
    update_tx: mpsc::Sender<InteractiveRuntimeUpdate>,
    active: Option<LiveStackHandle>,
    current_effort: ThinkingEffort,
    current_goal: Option<String>,
    offline: bool,
    offline_reason: Option<String>,
}

/// Launch the interactive 60 FPS `oh-my-soup` graphical TUI for `oms-next`.
///
/// Boots directly into the graphical TUI even in lean core-only builds where no provider
/// is compiled or configured yet, guiding the operator via inline `SETUP` notices and
/// live slash commands (`/provider`, `/model`, `/mode`, `/tools`, `/memory`, `/beads`,
/// `/doctor`, `/theme`, `/shape`, `/quit`).
pub async fn run_interactive_tui(
    cfg: OmsNextConfig,
    opts: RuntimeLaunchOptions,
    offline: bool,
    theme_override: Option<String>,
    shape_override: Option<String>,
) -> OmsResult<()> {
    let resolved_theme = theme_override
        .as_deref()
        .and_then(OmsTheme::builtin)
        .or_else(|| OmsTheme::builtin(&cfg.theme))
        .map(|t| t.name)
        .unwrap_or_else(|| "dark".to_owned());

    let resolved_shape = shape_override
        .as_deref()
        .and_then(ComposerShapeId::parse)
        .or_else(|| ComposerShapeId::parse(&cfg.composer_shape))
        .unwrap_or(ComposerShapeId::Band);

    let (approval_channel, approval_driver, _untrusted_ui_handle) =
        TrustedTuiApprovalChannel::new_isolated(32, Duration::from_secs(300));
    let approval_impl: Arc<dyn TrustedApprovalChannel> = if opts.auto_approve {
        Arc::new(AutoApproveTrustedChannel)
    } else {
        Arc::new(approval_channel)
    };

    let (update_tx, update_rx) = mpsc::channel::<InteractiveRuntimeUpdate>(1024);
    let (prompt_tx, mut prompt_rx) = mpsc::channel::<String>(32);
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<String>(64);
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

    let (git_branch, git_dirty) = detect_git_status(&opts.workspace).await;
    let home_dir = std::env::var("HOME").ok();

    let mut initial_active: Option<LiveStackHandle> = None;
    let mut initial_offline_reason: Option<String> = None;

    let (model_label, thinking_effort, context_window_tokens, initial_status_label) = if offline {
        let reason = "Running in --offline mode. Local UI & inspection slash commands (/theme, /shape, /provider, /doctor, /memory, /beads) are active; run /provider <name> or restart without --offline to chat.".to_owned();
        initial_offline_reason = Some(reason.clone());
        let _ = update_tx.try_send(InteractiveRuntimeUpdate::Engine(
            EngineEvent::SessionReady {
                session_id: SessionId::initial(),
                branch_id: BranchId::initial(),
                lease_epoch: LeaseEpoch::initial(),
            },
        ));
        let _ = update_tx.try_send(InteractiveRuntimeUpdate::ChromeUpdate {
            model_label: None,
            thinking_effort: None,
            context_window_tokens: None,
            status_label: Some(OFFLINE_MODEL_LABEL.to_owned()),
        });
        let _ = update_tx.try_send(InteractiveRuntimeUpdate::Notice {
            level: NoticeLevel::Warning,
            code: "OFFLINE".to_owned(),
            message: reason,
        });
        (
            OFFLINE_MODEL_LABEL.to_owned(),
            ThinkingEffort::parse(&cfg.thinking_effort).unwrap_or(ThinkingEffort::High),
            DEFAULT_CONTEXT_WINDOW_TOKENS,
            OFFLINE_MODEL_LABEL.to_owned(),
        )
    } else {
        match launch_live_stack(&cfg, &opts, Arc::clone(&approval_impl), update_tx.clone()).await {
            Ok(live) => {
                let model = live.stack.provider_spec.display_name.clone();
                let effort = ThinkingEffort::parse(&live.stack.provider_spec.thinking_effort)
                    .or_else(|| ThinkingEffort::parse(&cfg.thinking_effort))
                    .unwrap_or(ThinkingEffort::High);
                let ctx_win = live.stack.provider_spec.context_window_tokens.max(1);
                let status = format!("Ready ({})", live.stack.mode.as_str());

                if !live.stack.skipped_notices.is_empty() {
                    let _ = update_tx.try_send(InteractiveRuntimeUpdate::Notice {
                        level: NoticeLevel::Warning,
                        code: "STARTUP".to_owned(),
                        message: collapse_single_line(&live.stack.skipped_notices.join(" · ")),
                    });
                }
                initial_active = Some(live);
                (model, effort, ctx_win, status)
            }
            Err(reason) => {
                initial_offline_reason = Some(reason.clone());
                let compiled = compiled_module_features();
                let compiled_list = if compiled.is_empty() {
                    "core-only".to_owned()
                } else {
                    compiled.join(", ")
                };
                let setup_msg = format!(
                    "{} | Compiled ({}/{}): {} | Next: run `oms-next init`, or `oms-next module enable provider-anthropic && oms-next module apply`, or `/provider`.",
                    collapse_single_line(&reason),
                    compiled.len(),
                    all_module_entries().len(),
                    compiled_list
                );

                let _ = update_tx.try_send(InteractiveRuntimeUpdate::Engine(
                    EngineEvent::SessionReady {
                        session_id: SessionId::initial(),
                        branch_id: BranchId::initial(),
                        lease_epoch: LeaseEpoch::initial(),
                    },
                ));
                let _ = update_tx.try_send(InteractiveRuntimeUpdate::ChromeUpdate {
                    model_label: None,
                    thinking_effort: None,
                    context_window_tokens: None,
                    status_label: Some(LEAN_CORE_MODEL_LABEL.to_owned()),
                });
                let _ = update_tx.try_send(InteractiveRuntimeUpdate::Notice {
                    level: NoticeLevel::Warning,
                    code: "SETUP".to_owned(),
                    message: setup_msg,
                });

                (
                    LEAN_CORE_MODEL_LABEL.to_owned(),
                    ThinkingEffort::parse(&cfg.thinking_effort).unwrap_or(ThinkingEffort::High),
                    DEFAULT_CONTEXT_WINDOW_TOKENS,
                    LEAN_CORE_MODEL_LABEL.to_owned(),
                )
            }
        }
    };

    let chrome = UiChromeConfig {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        model_label,
        thinking_effort,
        cwd_display: opts.workspace.to_string_lossy().into_owned(),
        home_dir,
        git_branch,
        git_dirty,
        context_window_tokens,
        composer_shape: resolved_shape,
        theme_name: resolved_theme,
        ..UiChromeConfig::default()
    };

    let mut worker_state = TuiWorkerState {
        cfg,
        opts,
        approval_impl,
        update_tx,
        active: initial_active,
        current_effort: thinking_effort,
        current_goal: None,
        offline,
        offline_reason: initial_offline_reason,
    };

    let worker_handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut shutdown_rx) => {
                    break;
                }
                maybe_cmd = cmd_rx.recv() => {
                    match maybe_cmd {
                        Some(cmd) => {
                            if handle_runtime_command(&mut worker_state, &cmd, &mut shutdown_rx).await {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                maybe_prompt = prompt_rx.recv() => {
                    match maybe_prompt {
                        Some(prompt) => {
                            if handle_user_prompt(&mut worker_state, prompt, &mut shutdown_rx).await {
                                break;
                            }
                        }
                        None => break,
                    }
                }
            }
        }

        teardown_live_stack(worker_state.active.take()).await;
    });

    let mut tui_session = InteractiveTuiSession::new(chrome, approval_driver, update_rx, prompt_tx)
        .with_runtime_command_tx(cmd_tx);
    tui_session.state.dock.status_label = initial_status_label;

    let run_res = tui_session.run_terminal().await;

    // Closing `tui_session` drops `prompt_tx` & `cmd_tx` and signals `shutdown_tx`
    // so any in-flight turn or hot-swap exits cleanly and runs confined tool teardown.
    drop(tui_session);
    let _ = shutdown_tx.send(true);
    let abort_handle = worker_handle.abort_handle();
    if tokio::time::timeout(SHUTDOWN_TIMEOUT, worker_handle)
        .await
        .is_err()
    {
        abort_handle.abort();
    }

    run_res.map_err(|e| format!("interactive TUI session error: {e}"))
}

async fn launch_live_stack(
    cfg: &OmsNextConfig,
    opts: &RuntimeLaunchOptions,
    approval_impl: Arc<dyn TrustedApprovalChannel>,
    update_tx: mpsc::Sender<InteractiveRuntimeUpdate>,
) -> OmsResult<LiveStackHandle> {
    let (coord_event_tx, mut coord_event_rx) =
        broadcast::channel::<EngineEvent>(DEFAULT_EVENT_CHANNEL_CAPACITY);

    let active_turn_id = Arc::new(AtomicU64::new(1));
    let streamed_chars = Arc::new(AtomicU64::new(0));
    let redactor_slot: Arc<RwLock<Option<StreamingLiteralRedactor>>> =
        Arc::new(RwLock::new(None));

    let thinking_hook: ThinkingDeltaHook = {
        let active_turn_for_think = Arc::clone(&active_turn_id);
        let streamed_chars_for_think = Arc::clone(&streamed_chars);
        let redactor_for_think = Arc::clone(&redactor_slot);
        let update_tx_for_think = update_tx.clone();
        Arc::new(move |delta: &str| {
            if delta.is_empty() {
                return;
            }
            let clean = match redactor_for_think.read() {
                Ok(guard) => match guard.as_ref() {
                    Some(redactor) => scrub_with_redactor(redactor, delta),
                    None => delta.to_owned(),
                },
                Err(_) => delta.to_owned(),
            };
            if clean.is_empty() {
                return;
            }
            let tid = active_turn_for_think.load(Ordering::Acquire).max(1);
            let est_tokens = ((clean.len() as u64).saturating_add(3) / 4).max(1);
            streamed_chars_for_think.fetch_add(clean.len() as u64, Ordering::Relaxed);
            let _ = update_tx_for_think.try_send(InteractiveRuntimeUpdate::ThinkingDelta {
                turn_id: TurnId::new(tid),
                delta: clean,
                tokens_delta: est_tokens,
            });
        })
    };

    let stack = build_runtime_stack(
        cfg,
        opts,
        approval_impl,
        Some(coord_event_tx),
        Some(thinking_hook),
    )
    .await?;

    if let Ok(mut guard) = redactor_slot.write() {
        *guard = Some(stack.redactor.clone());
    }

    let active_turn_for_events = Arc::clone(&active_turn_id);
    let streamed_chars_for_events = Arc::clone(&streamed_chars);
    let update_tx_events = update_tx;

    let event_forwarder = tokio::spawn(async move {
        let mut turn_started_at = Instant::now();
        loop {
            match coord_event_rx.recv().await {
                Ok(ev) => {
                    match &ev {
                        EngineEvent::TurnStarted { turn_id, .. } => {
                            active_turn_for_events.store(turn_id.as_u64(), Ordering::Release);
                            streamed_chars_for_events.store(0, Ordering::Relaxed);
                            turn_started_at = Instant::now();
                        }
                        EngineEvent::AssistantTextDelta { delta, .. } if !delta.is_empty() => {
                            let total_chars = streamed_chars_for_events
                                .fetch_add(delta.len() as u64, Ordering::Relaxed)
                                .saturating_add(delta.len() as u64);
                            let elapsed = turn_started_at.elapsed().as_secs_f64();
                            if elapsed >= 0.1 {
                                let est_toks = (total_chars as f64) / 4.0;
                                let _ = update_tx_events.try_send(
                                    InteractiveRuntimeUpdate::Telemetry {
                                        tok_per_sec: Some(est_toks / elapsed),
                                        context_used_tokens: None,
                                    },
                                );
                            }
                        }
                        _ => {}
                    }
                    if update_tx_events
                        .send(InteractiveRuntimeUpdate::Engine(ev))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    Ok(LiveStackHandle {
        stack,
        event_forwarder,
        streamed_chars,
    })
}

async fn teardown_live_stack(active: Option<LiveStackHandle>) {
    let Some(mut live) = active else {
        return;
    };
    let _ = live.stack.coordinator.tools().shutdown_confined_tools().await;
    let _ = live.stack.tool_host.shutdown_all().await;
    drop(live.stack);
    let abort = live.event_forwarder.abort_handle();
    if tokio::time::timeout(Duration::from_secs(2), live.event_forwarder)
        .await
        .is_err()
    {
        abort.abort();
    }
}

/// Returns `true` if shutdown was signaled while processing the prompt.
async fn handle_user_prompt(
    state: &mut TuiWorkerState,
    prompt: String,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    let Some(live) = state.active.as_mut() else {
        let code = if state.offline {
            "OFFLINE"
        } else {
            "NO_PROVIDER"
        };
        let msg = state.offline_reason.clone().unwrap_or_else(|| {
            "No live provider active. Run `/provider` to inspect/switch providers or `oms-next init`."
                .to_owned()
        });
        send_notice(&state.update_tx, NoticeLevel::Warning, code, &msg).await;
        return false;
    };

    let started = Instant::now();
    let redactor = live.stack.redactor.clone();
    let streamed_chars = Arc::clone(&live.streamed_chars);

    tokio::select! {
        biased;
        _ = wait_for_shutdown(shutdown_rx) => true,
        turn_res = live.stack.coordinator.run_turn(&prompt) => {
            match turn_res {
                Ok(summary) => {
                    let total_tokens = summary
                        .usage
                        .input_tokens
                        .saturating_add(summary.usage.output_tokens);
                    let elapsed = started.elapsed().as_secs_f64().max(0.001);
                    let est_from_chars =
                        streamed_chars.load(Ordering::Relaxed).saturating_add(3) / 4;
                    let out_tokens = summary.usage.output_tokens.max(est_from_chars);
                    let tps = (out_tokens > 0).then(|| (out_tokens as f64) / elapsed);
                    let _ = state
                        .update_tx
                        .send(InteractiveRuntimeUpdate::Telemetry {
                            tok_per_sec: tps,
                            context_used_tokens: (total_tokens > 0).then_some(total_tokens),
                        })
                        .await;
                }
                Err(err) => {
                    let msg = scrub_with_redactor(&redactor, &err.to_string());
                    let _ = state
                        .update_tx
                        .send(InteractiveRuntimeUpdate::Engine(EngineEvent::Error {
                            code: "TURN_ERROR".to_owned(),
                            message: msg,
                        }))
                        .await;
                }
            }
            false
        }
    }
}

/// Returns `true` if shutdown was signaled while executing a runtime slash command.
async fn handle_runtime_command(
    state: &mut TuiWorkerState,
    raw_cmd: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    let trimmed = raw_cmd.trim();

    if let Some(pref_rest) = trimmed.strip_prefix("__pref:") {
        let mut parts = pref_rest.splitn(2, ':');
        if let (Some(theme), Some(shape)) = (parts.next(), parts.next()) {
            if !theme.trim().is_empty() {
                state.cfg.theme = theme.trim().to_owned();
            }
            if !shape.trim().is_empty() {
                state.cfg.composer_shape = shape.trim().to_owned();
            }
            // Best-effort persistence (ignore errors if $HOME / XDG_CONFIG_HOME is read-only).
            let _ = state.cfg.save_default();
        }
        return false;
    }

    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("").to_ascii_lowercase();
    let arg = parts.next().map(str::trim).unwrap_or("");

    match cmd.as_str() {
        "/model" => handle_model_command(state, arg, shutdown_rx).await,
        "/provider" | "/providers" => handle_provider_command(state, arg, shutdown_rx).await,
        "/tools" => {
            handle_tools_command(state).await;
            false
        }
        "/memory" => {
            handle_memory_command(state, arg).await;
            false
        }
        "/beads" | "/board" => {
            handle_beads_command(state).await;
            false
        }
        "/mode" => handle_mode_command(state, arg, shutdown_rx).await,
        "/plan" => {
            let current_mode = active_mode(state);
            let next_mode = if current_mode == ExecutionModeChoice::Plan {
                ExecutionModeChoice::Normal
            } else {
                ExecutionModeChoice::Plan
            };
            switch_mode(state, next_mode, shutdown_rx).await
        }
        "/goal" => {
            handle_goal_command(state, arg).await;
            false
        }
        "/compact" => {
            handle_compact_command(state).await;
            false
        }
        "/doctor" => {
            handle_doctor_command(state).await;
            false
        }
        "/status" | "/session" => {
            handle_status_command(state).await;
            false
        }
        _ => {
            send_notice(
                &state.update_tx,
                NoticeLevel::Warning,
                "CMD",
                &format!("Unhandled runtime command `{trimmed}`"),
            )
            .await;
            false
        }
    }
}

async fn handle_model_command(
    state: &mut TuiWorkerState,
    arg: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    if arg.is_empty() {
        let statuses = discover_provider_statuses(state.opts.oms_agent_dir.as_deref());
        let ready: Vec<String> = statuses
            .iter()
            .filter(|s| s.compiled && s.configured)
            .map(|s| format!("{} ({})", s.kind.as_str(), s.default_model))
            .collect();
        let active_summary = match &state.active {
            Some(live) => format!(
                "Active: {} ({}/{}) · effort={} · ctx={} · source={}",
                live.stack.provider_spec.display_name,
                live.stack.provider_spec.provider_id,
                live.stack.provider_spec.model_id,
                state.current_effort.as_str(),
                live.stack.provider_spec.context_window_tokens,
                live.stack.provider_spec.source
            ),
            None => format!(
                "Active: none ({}) · effort={}",
                if state.offline {
                    OFFLINE_MODEL_LABEL
                } else {
                    LEAN_CORE_MODEL_LABEL
                },
                state.current_effort.as_str()
            ),
        };
        send_notice(&state.update_tx, NoticeLevel::Warning, "MODEL", &active_summary).await;
        let ready_summary = if ready.is_empty() {
            "Ready providers: none (run `/provider` or `oms-next init`)".to_owned()
        } else {
            format!("Ready providers: {}", ready.join(", "))
        };
        send_notice(&state.update_tx, NoticeLevel::Warning, "MODEL", &ready_summary).await;
        return false;
    }

    if let Some(effort) = ThinkingEffort::parse(arg) {
        state.current_effort = effort;
        state.cfg.thinking_effort = effort.as_str().to_owned();
        let _ = state
            .update_tx
            .send(InteractiveRuntimeUpdate::ChromeUpdate {
                model_label: None,
                thinking_effort: Some(effort),
                context_window_tokens: None,
                status_label: None,
            })
            .await;
        send_notice(
            &state.update_tx,
            NoticeLevel::Warning,
            "MODEL",
            &format!("Thinking effort set to `{}`", effort.as_str()),
        )
        .await;
        return false;
    }

    let (parsed_kind, model_id, parsed_effort) = parse_model_target(arg);
    if let Some(kind) = parsed_kind {
        if !kind.is_compiled() {
            send_multiline_notice(
                &state.update_tx,
                NoticeLevel::Warning,
                "MODULE",
                &format_enable_hint(kind.feature_name(), None),
            )
            .await;
            return false;
        }
    }

    let mut next_cfg = state.cfg.clone();
    let mut next_opts = state.opts.clone();
    if let Some(kind) = parsed_kind {
        let prev_kind = state
            .active
            .as_ref()
            .map(|l| l.stack.provider_spec.kind)
            .or_else(|| {
                state
                    .opts
                    .provider_override
                    .as_deref()
                    .and_then(ProviderKind::parse)
            });
        if prev_kind != Some(kind) {
            next_opts.endpoint_override = None;
            next_cfg.endpoint_override = None;
        }
        next_opts.provider_override = Some(kind.as_str().to_owned());
    }
    let resolved_model_arg = if model_id.is_empty() {
        parsed_kind
            .map(|k| format!("{}/{}", k.as_str(), k.default_model()))
            .unwrap_or_else(|| arg.to_owned())
    } else {
        arg.to_owned()
    };
    next_opts.model_override = Some(resolved_model_arg);

    let explicit_effort = parsed_effort
        .as_deref()
        .and_then(ThinkingEffort::parse);
    if let Some(eff) = explicit_effort {
        next_cfg.thinking_effort = eff.as_str().to_owned();
    }

    hot_swap_stack(
        state,
        next_cfg,
        next_opts,
        explicit_effort,
        "MODEL",
        shutdown_rx,
    )
    .await
}

async fn handle_provider_command(
    state: &mut TuiWorkerState,
    arg: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    if arg.is_empty() {
        let statuses = discover_provider_statuses(state.opts.oms_agent_dir.as_deref());
        let active_id = state
            .active
            .as_ref()
            .map(|l| l.stack.provider_spec.provider_id.as_str())
            .unwrap_or("none");

        let compiled_count = statuses.iter().filter(|s| s.compiled).count();
        let ready_count = statuses.iter().filter(|s| s.compiled && s.configured).count();

        send_notice(
            &state.update_tx,
            NoticeLevel::Warning,
            "PROVIDER",
            &format!(
                "Active: {active_id} · {compiled_count}/{} compiled · {ready_count} ready · Switch: /provider <name>",
                statuses.len()
            ),
        )
        .await;

        for chunk in statuses.chunks(3) {
            let line = chunk
                .iter()
                .map(|st| {
                    let badge = match (st.compiled, st.configured) {
                        (true, true) => "[compiled][ready]".to_owned(),
                        (true, false) => {
                            let hint = st
                                .env_hints
                                .first()
                                .map(String::as_str)
                                .unwrap_or("unconfigured");
                            format!("[compiled][set {hint}]")
                        }
                        (false, _) => "[not compiled]".to_owned(),
                    };
                    format!("{} {badge}", st.kind.as_str())
                })
                .collect::<Vec<_>>()
                .join("  |  ");
            send_notice(&state.update_tx, NoticeLevel::Warning, "PROVIDER", &line).await;
        }

        if compiled_count < statuses.len() {
            send_notice(
                &state.update_tx,
                NoticeLevel::Warning,
                "PROVIDER",
                "Enable missing provider: `oms-next module enable provider-<name> && oms-next module apply`",
            )
            .await;
        }
        return false;
    }

    let Some(kind) = ProviderKind::parse(arg) else {
        let names = ProviderKind::ALL
            .iter()
            .map(|k| k.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        send_notice(
            &state.update_tx,
            NoticeLevel::Warning,
            "PROVIDER",
            &format!("Unknown provider `{arg}`. Supported: {names}"),
        )
        .await;
        return false;
    };

    if !kind.is_compiled() {
        send_multiline_notice(
            &state.update_tx,
            NoticeLevel::Warning,
            "MODULE",
            &format_enable_hint(kind.feature_name(), None),
        )
        .await;
        return false;
    }

    let mut next_cfg = state.cfg.clone();
    let mut next_opts = state.opts.clone();
    let prev_kind = state
        .active
        .as_ref()
        .map(|l| l.stack.provider_spec.kind)
        .or_else(|| {
            state
                .opts
                .provider_override
                .as_deref()
                .and_then(ProviderKind::parse)
        });
    if prev_kind != Some(kind) {
        next_opts.endpoint_override = None;
        next_cfg.endpoint_override = None;
    }
    next_opts.provider_override = Some(kind.as_str().to_owned());
    next_opts.model_override = Some(format!("{}/{}", kind.as_str(), kind.default_model()));

    hot_swap_stack(state, next_cfg, next_opts, None, "PROVIDER", shutdown_rx).await
}

async fn handle_tools_command(state: &TuiWorkerState) {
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
    send_notice(&state.update_tx, NoticeLevel::Warning, "TOOLS", &active_tools).await;

    let tool_entries: Vec<_> = all_module_entries()
        .into_iter()
        .filter(|e| e.slot == ModuleSlot::Tool)
        .collect();
    let compiled: Vec<&str> = tool_entries
        .iter()
        .filter(|e| e.compiled)
        .map(|e| e.short_name)
        .collect();
    let dynamic_only: Vec<&str> = tool_entries
        .iter()
        .filter(|e| !e.compiled)
        .filter_map(|e| e.store_module_id)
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
            &format!("Store-loadable without recompile: {}", dynamic_only.join(", ")),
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

async fn handle_memory_command(state: &TuiWorkerState, arg: &str) {
    let mem_choice = state.opts.memory_override.unwrap_or(state.cfg.memory);
    let query = (!arg.is_empty()).then_some(arg);

    match query_memory_status_and_recall(&state.opts.data_dir, mem_choice, query, 5) {
        Ok(val) => {
            for line in format_memory_json(&val, mem_choice.as_str(), query) {
                send_notice(&state.update_tx, NoticeLevel::Warning, "MEMORY", &line).await;
            }
        }
        Err(err) => {
            send_notice(&state.update_tx, NoticeLevel::Warning, "MEMORY", &err).await;
        }
    }
}

async fn handle_beads_command(state: &TuiWorkerState) {
    match inspect_beads_summary(&state.opts.workspace) {
        Ok(val) => {
            for line in format_beads_json(&val) {
                send_notice(&state.update_tx, NoticeLevel::Warning, "BEADS", &line).await;
            }
        }
        Err(err) => {
            if !cfg!(feature = "tool-board") {
                send_multiline_notice(
                    &state.update_tx,
                    NoticeLevel::Warning,
                    "BEADS",
                    &format_enable_hint("tool-board", Some("oms/tool-board")),
                )
                .await;
            } else {
                send_notice(&state.update_tx, NoticeLevel::Warning, "BEADS", &err).await;
            }
        }
    }
}

async fn handle_mode_command(
    state: &mut TuiWorkerState,
    arg: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    if arg.is_empty() {
        let mode = active_mode(state);
        let mw_note = if cfg!(feature = "middleware-core") {
            "middleware-core compiled"
        } else {
            "middleware-core not compiled (enable for Plan/Explore gates)"
        };
        send_notice(
            &state.update_tx,
            NoticeLevel::Warning,
            "MODE",
            &format!("Active mode: {} · Valid: normal, plan, explore · {mw_note}", mode.as_str()),
        )
        .await;
        return false;
    }

    let Some(next_mode) = ExecutionModeChoice::parse(arg) else {
        send_notice(
            &state.update_tx,
            NoticeLevel::Warning,
            "MODE",
            &format!("Unknown mode `{arg}`. Valid modes: normal, plan, explore"),
        )
        .await;
        return false;
    };

    switch_mode(state, next_mode, shutdown_rx).await
}

async fn switch_mode(
    state: &mut TuiWorkerState,
    next_mode: ExecutionModeChoice,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    let mut next_cfg = state.cfg.clone();
    next_cfg.mode = next_mode;
    let mut next_opts = state.opts.clone();
    next_opts.mode_override = Some(next_mode);

    if state.active.is_some() {
        return hot_swap_stack(state, next_cfg, next_opts, None, "MODE", shutdown_rx).await;
    }

    state.cfg = next_cfg;
    state.opts = next_opts;
    let status = if state.offline {
        format!("offline ({})", next_mode.as_str())
    } else {
        format!("lean core ({})", next_mode.as_str())
    };
    let _ = state
        .update_tx
        .send(InteractiveRuntimeUpdate::ChromeUpdate {
            model_label: None,
            thinking_effort: None,
            context_window_tokens: None,
            status_label: Some(status),
        })
        .await;
    send_notice(
        &state.update_tx,
        NoticeLevel::Warning,
        "MODE",
        &format!("Execution mode set to `{}`", next_mode.as_str()),
    )
    .await;
    false
}

async fn handle_goal_command(state: &mut TuiWorkerState, arg: &str) {
    if arg.is_empty() {
        let msg = match &state.current_goal {
            Some(goal) => format!("Active session goal: {goal}"),
            None => "No session goal set. Usage: `/goal <description>` or `/goal clear`.".to_owned(),
        };
        send_notice(&state.update_tx, NoticeLevel::Warning, "GOAL", &msg).await;
        return;
    }

    if matches!(arg.to_ascii_lowercase().as_str(), "clear" | "none" | "off") {
        state.current_goal = None;
        send_notice(&state.update_tx, NoticeLevel::Warning, "GOAL", "Cleared active session goal.").await;
        return;
    }

    state.current_goal = Some(arg.to_owned());
    send_notice(
        &state.update_tx,
        NoticeLevel::Warning,
        "GOAL",
        &format!("Session goal set: {arg}"),
    )
    .await;
}

async fn handle_compact_command(state: &mut TuiWorkerState) {
    let Some(live) = state.active.as_mut() else {
        send_notice(
            &state.update_tx,
            NoticeLevel::Warning,
            "COMPACT",
            "No active live session to compact.",
        )
        .await;
        return;
    };

    let msg_count = live.stack.coordinator.transcript().len();
    let drained = live
        .stack
        .coordinator
        .drain_pending_retention()
        .await
        .unwrap_or(0);
    let comp_note = if cfg!(feature = "middleware-core") {
        "ShakeCompaction active (`middleware-core`)"
    } else {
        "Enable `middleware-core` for Verus-verified ShakeCompaction"
    };
    send_notice(
        &state.update_tx,
        NoticeLevel::Warning,
        "COMPACT",
        &format!(
            "Session #{} · {msg_count} canonical messages · {drained} memory retention record(s) flushed · {comp_note}",
            live.stack.session_id.as_u64()
        ),
    )
    .await;
}

async fn handle_doctor_command(state: &TuiWorkerState) {
    let entries = all_module_entries();
    let compiled = compiled_module_features();
    let statuses = discover_provider_statuses(state.opts.oms_agent_dir.as_deref());
    let ready_providers = statuses.iter().filter(|s| s.compiled && s.configured).count();

    let linked_kernels = 4usize
        + usize::from(cfg!(feature = "tool-board")) * 2
        + usize::from(cfg!(feature = "memory-mnemopi"))
        + usize::from(cfg!(feature = "middleware-core") || cfg!(feature = "tool-desktop"));

    send_notice(
        &state.update_tx,
        NoticeLevel::Warning,
        "DOCTOR",
        &format!(
            "Verus Kernels: 8 ecosystem kernels (1,312 proofs; {linked_kernels} linked in this binary) · Modules: {}/{} compiled",
            compiled.len(),
            entries.len()
        ),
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
                live.stack.observer_label,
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
                state.opts.memory_override.unwrap_or(state.cfg.memory).as_str(),
                state.opts.observer_override.unwrap_or(state.cfg.observer).as_str(),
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

async fn handle_status_command(state: &TuiWorkerState) {
    let goal_part = state
        .current_goal
        .as_deref()
        .map(|g| format!(" · goal={g}"))
        .unwrap_or_default();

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
            live.stack.observer_label,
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

/// Tear down the active `tool_host`/stack cleanly, rebuild `ActiveRuntimeStack` with updated
/// options, update top powerline chrome LIVE, and post a confirmation notice.
/// Returns `true` if shutdown was signaled while rebuilding.
async fn hot_swap_stack(
    state: &mut TuiWorkerState,
    next_cfg: OmsNextConfig,
    mut next_opts: RuntimeLaunchOptions,
    explicit_effort: Option<ThinkingEffort>,
    notice_code: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    let had_previous = state.active.is_some();
    let prev_cfg = state.cfg.clone();
    let mut prev_opts = state.opts.clone();
    if let Some(live) = &state.active {
        let sid = live.stack.session_id.as_u64();
        next_opts.session_id = Some(sid);
        prev_opts.session_id = Some(sid);
    }

    // 1. Shut down the old confined tool host & coordinator cleanly BEFORE launching the new stack.
    teardown_live_stack(state.active.take()).await;

    // 2. Build the new live runtime stack (interruptible on shutdown).
    let build_res = tokio::select! {
        biased;
        _ = wait_for_shutdown(shutdown_rx) => return true,
        res = launch_live_stack(
            &next_cfg,
            &next_opts,
            Arc::clone(&state.approval_impl),
            state.update_tx.clone(),
        ) => res,
    };

    match build_res {
        Ok(new_live) => {
            let effort = explicit_effort
                .or_else(|| ThinkingEffort::parse(&new_live.stack.provider_spec.thinking_effort))
                .or_else(|| ThinkingEffort::parse(&next_cfg.thinking_effort))
                .unwrap_or(state.current_effort);
            let display_name = new_live.stack.provider_spec.display_name.clone();
            let provider_id = new_live.stack.provider_spec.provider_id.clone();
            let model_id = new_live.stack.provider_spec.model_id.clone();
            let ctx_win = new_live.stack.provider_spec.context_window_tokens.max(1);
            let mode = new_live.stack.mode;
            let skipped = new_live.stack.skipped_notices.clone();

            state.cfg = next_cfg;
            state.opts = next_opts;
            state.current_effort = effort;
            state.offline = false;
            state.offline_reason = None;
            state.active = Some(new_live);

            let _ = state
                .update_tx
                .send(InteractiveRuntimeUpdate::ChromeUpdate {
                    model_label: Some(display_name.clone()),
                    thinking_effort: Some(effort),
                    context_window_tokens: Some(ctx_win),
                    status_label: Some(format!("Ready ({})", mode.as_str())),
                })
                .await;

            send_notice(
                &state.update_tx,
                NoticeLevel::Warning,
                notice_code,
                &format!(
                    "Active runtime switched: {display_name} ({provider_id}/{model_id}) · effort={} · mode={}",
                    effort.as_str(),
                    mode.as_str()
                ),
            )
            .await;

            if !skipped.is_empty() {
                send_notice(
                    &state.update_tx,
                    NoticeLevel::Warning,
                    "STARTUP",
                    &skipped.join(" · "),
                )
                .await;
            }
            false
        }
        Err(err) => {
            send_notice(
                &state.update_tx,
                NoticeLevel::Error,
                notice_code,
                &format!("Switch failed: {err}"),
            )
            .await;

            // Attempt clean restoration of the previous stack so the operator is never left stranded.
            if had_previous {
                let restore_res = tokio::select! {
                    biased;
                    _ = wait_for_shutdown(shutdown_rx) => return true,
                    res = launch_live_stack(
                        &prev_cfg,
                        &prev_opts,
                        Arc::clone(&state.approval_impl),
                        state.update_tx.clone(),
                    ) => res,
                };
                if let Ok(restored) = restore_res {
                    let display_name = restored.stack.provider_spec.display_name.clone();
                    let ctx_win = restored.stack.provider_spec.context_window_tokens.max(1);
                    let mode = restored.stack.mode;
                    state.active = Some(restored);
                    let _ = state
                        .update_tx
                        .send(InteractiveRuntimeUpdate::ChromeUpdate {
                            model_label: Some(display_name.clone()),
                            thinking_effort: Some(state.current_effort),
                            context_window_tokens: Some(ctx_win),
                            status_label: Some(format!("Ready ({})", mode.as_str())),
                        })
                        .await;
                    send_notice(
                        &state.update_tx,
                        NoticeLevel::Warning,
                        notice_code,
                        &format!("Restored previous runtime ({display_name})."),
                    )
                    .await;
                    return false;
                }
            }

            state.offline_reason = Some(err);
            let fallback_lbl = if state.offline {
                OFFLINE_MODEL_LABEL
            } else {
                LEAN_CORE_MODEL_LABEL
            };
            let _ = state
                .update_tx
                .send(InteractiveRuntimeUpdate::ChromeUpdate {
                    model_label: Some(fallback_lbl.to_owned()),
                    thinking_effort: None,
                    context_window_tokens: None,
                    status_label: Some(fallback_lbl.to_owned()),
                })
                .await;
            false
        }
    }
}

fn active_mode(state: &TuiWorkerState) -> ExecutionModeChoice {
    state
        .active
        .as_ref()
        .map(|l| l.stack.mode)
        .unwrap_or_else(|| state.opts.mode_override.unwrap_or(state.cfg.mode))
}

fn collapse_single_line(raw: &str) -> String {
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" | ")
}

async fn send_notice(
    tx: &mpsc::Sender<InteractiveRuntimeUpdate>,
    level: NoticeLevel,
    code: &str,
    message: &str,
) {
    let _ = tx
        .send(InteractiveRuntimeUpdate::Notice {
            level,
            code: code.to_owned(),
            message: collapse_single_line(message),
        })
        .await;
}

async fn send_multiline_notice(
    tx: &mpsc::Sender<InteractiveRuntimeUpdate>,
    level: NoticeLevel,
    code: &str,
    message: &str,
) {
    let mut sent_any = false;
    for line in message.lines().map(str::trim).filter(|l| !l.is_empty()) {
        sent_any = true;
        let _ = tx
            .send(InteractiveRuntimeUpdate::Notice {
                level,
                code: code.to_owned(),
                message: line.to_owned(),
            })
            .await;
    }
    if !sent_any {
        send_notice(tx, level, code, message).await;
    }
}

fn format_memory_json(val: &Value, backend_fallback: &str, query: Option<&str>) -> Vec<String> {
    let mut lines = Vec::new();
    let backend = val
        .get("backend")
        .and_then(Value::as_str)
        .unwrap_or(backend_fallback);
    let status = val
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("ok");
    let count = val
        .get("entries")
        .or_else(|| val.get("entry_count"))
        .or_else(|| val.get("count"))
        .and_then(Value::as_u64);
    let path = val
        .get("path")
        .or_else(|| val.get("db_path"))
        .and_then(Value::as_str);

    let mut header = format!("backend={backend} · status={status}");
    if let Some(n) = count {
        header.push_str(&format!(" · entries={n}"));
    }
    if let Some(p) = path {
        header.push_str(&format!(" · path={p}"));
    }
    if let Some(q) = query {
        header.push_str(&format!(" · query=\"{q}\""));
    }
    lines.push(header);

    if let Some(note) = val.get("message").or_else(|| val.get("note")).and_then(Value::as_str) {
        lines.push(collapse_single_line(note));
    }

    if let Some(results) = val
        .get("results")
        .or_else(|| val.get("hits"))
        .or_else(|| val.get("matches"))
        .and_then(Value::as_array)
    {
        if results.is_empty() && query.is_some() {
            lines.push("No memory matches found.".to_owned());
        } else {
            for (idx, item) in results.iter().take(5).enumerate() {
                let text = item
                    .get("summary")
                    .or_else(|| item.get("text"))
                    .or_else(|| item.get("content"))
                    .and_then(Value::as_str)
                    .map(collapse_single_line)
                    .unwrap_or_else(|| item.to_string());
                let preview: String = text.chars().take(120).collect();
                lines.push(format!("[{}] {preview}", idx + 1));
            }
        }
    }

    lines
}

fn format_beads_json(val: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    let ready = val
        .get("ready_count")
        .or_else(|| val.get("ready"))
        .and_then(|v| v.as_u64().or_else(|| v.as_array().map(|a| a.len() as u64)));
    let blocked = val
        .get("blocked_count")
        .or_else(|| val.get("blocked"))
        .and_then(|v| v.as_u64().or_else(|| v.as_array().map(|a| a.len() as u64)));
    let open = val
        .get("open_count")
        .or_else(|| val.get("open"))
        .and_then(|v| v.as_u64().or_else(|| v.as_array().map(|a| a.len() as u64)));
    let closed = val
        .get("closed_count")
        .or_else(|| val.get("closed"))
        .and_then(|v| v.as_u64().or_else(|| v.as_array().map(|a| a.len() as u64)));
    let total = val
        .get("total")
        .or_else(|| val.get("total_count"))
        .and_then(Value::as_u64);

    if ready.is_some() || blocked.is_some() || open.is_some() || closed.is_some() || total.is_some()
    {
        lines.push(format!(
            "Beads DAG · ready={} · blocked={} · open={} · closed={}{}",
            ready.unwrap_or(0),
            blocked.unwrap_or(0),
            open.unwrap_or(0),
            closed.unwrap_or(0),
            total.map(|t| format!(" · total={t}")).unwrap_or_default()
        ));
    } else if let Some(msg) = val.get("message").and_then(Value::as_str) {
        lines.push(collapse_single_line(msg));
    } else {
        lines.push(collapse_single_line(&val.to_string()));
    }

    if let Some(items) = val
        .get("ready_beads")
        .or_else(|| val.get("ready"))
        .or_else(|| val.get("items"))
        .and_then(Value::as_array)
    {
        for item in items.iter().take(5) {
            if let Some(s) = item.as_str() {
                lines.push(format!("• {s}"));
            } else {
                let id = item.get("id").and_then(Value::as_str).unwrap_or("bead");
                let title = item
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let status = item
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("ready");
                lines.push(format!("• [{id}] ({status}) {title}"));
            }
        }
    }

    lines
}

async fn wait_for_shutdown(shutdown_rx: &mut watch::Receiver<bool>) {
    if *shutdown_rx.borrow() {
        return;
    }
    while shutdown_rx.changed().await.is_ok() {
        if *shutdown_rx.borrow() {
            return;
        }
    }
}
