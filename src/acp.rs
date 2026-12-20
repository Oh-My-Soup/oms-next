//! Agent Client Protocol (ACP) JSON-RPC 2.0 IDE stdio server frontend for `oms-next`
//! (`#[cfg(feature = "frontend-acp")]`).
//!
//! Serves newline-delimited JSON-RPC 2.0 frames strictly over stdin/stdout (never writing
//! logs or diagnostics to stdout), managing live durable [`ActiveRuntimeStack`] sessions
//! with concurrent steering, cancellation, and redacted `session/update` event streaming.

#![forbid(unsafe_code)]

use crate::config::{OmsNextConfig, OmsResult};
use crate::providers::parse_model_target;
use crate::runtime_stack::{
    build_runtime_stack, scrub_with_redactor, ActiveRuntimeStack, RuntimeLaunchOptions,
};
use async_trait::async_trait;
use oms_contracts::{
    ContentBlock, EngineEvent, HostUiRequest, ProviderFinishReason, RunId, ToolOutcome, TurnId,
};
use oms_frontend_acp::{
    AcpError, AcpServer, AcpSessionBackend, CancelParams, CancelResult, ForkSessionParams,
    ForkSessionResult, LoadSessionParams, LoadSessionResult, NewSessionParams, NewSessionResult,
    PromptParams, PromptResult, SteeringParams, SteeringResult,
};
use oms_runtime::{
    AutoApproveTrustedChannel, DenyAllApprovalChannel, DEFAULT_EVENT_CHANNEL_CAPACITY,
};
use oms_sdk::TrustedApprovalChannel;
use oms_security_runtime::StreamingLiteralRedactor;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot, watch, Mutex};

const SESSION_TEARDOWN_TIMEOUT: Duration = Duration::from_secs(2);

struct SessionControlState {
    last_run_id: u64,
    last_turn_id: u64,
    cancel_gen: u64,
    pending_steering: Vec<String>,
    cancelled_runs: Vec<(u64, Option<String>)>,
}

struct LiveAcpSession {
    canonical_id: String,
    parent_session_id: Option<String>,
    stack: Mutex<ActiveRuntimeStack>,
    event_tx: broadcast::Sender<EngineEvent>,
    cancel_tx: watch::Sender<u64>,
    control: Mutex<SessionControlState>,
    launch_opts: RuntimeLaunchOptions,
}

/// Live [`AcpSessionBackend`] backed by real `oms-next` [`ActiveRuntimeStack`] sessions.
pub struct LiveAcpBackend {
    cfg: OmsNextConfig,
    base_opts: RuntimeLaunchOptions,
    sessions: Mutex<BTreeMap<String, Arc<LiveAcpSession>>>,
}

impl LiveAcpBackend {
    /// Construct a new live ACP backend using the loaded `oms-next` profile & launch options.
    pub fn new(cfg: OmsNextConfig, base_opts: RuntimeLaunchOptions) -> Self {
        Self {
            cfg,
            base_opts,
            sessions: Mutex::new(BTreeMap::new()),
        }
    }

    async fn lookup_session(&self, raw_id: &str) -> Result<Arc<LiveAcpSession>, AcpError> {
        let guard = self.sessions.lock().await;
        if let Some(sess) = guard.get(raw_id) {
            return Ok(Arc::clone(sess));
        }
        if let Ok(num) = parse_numeric_session_id(raw_id) {
            let canonical = format!("sess-{num}");
            if let Some(sess) = guard.get(&canonical) {
                return Ok(Arc::clone(sess));
            }
        }
        Err(AcpError::SessionNotFound(raw_id.to_owned()))
    }

    /// Inspect recorded cancelled runs for a live session (diagnostics/testing).
    pub async fn cancelled_runs(&self, session_id: &str) -> Vec<(u64, Option<String>)> {
        let Ok(session) = self.lookup_session(session_id).await else {
            return Vec::new();
        };
        let ctrl = session.control.lock().await;
        ctrl.cancelled_runs.clone()
    }

    /// Cancel any in-flight turns and cleanly tear down all confined tool hosts across sessions.
    pub async fn shutdown_all(&self) {
        let drained: Vec<Arc<LiveAcpSession>> = {
            let mut guard = self.sessions.lock().await;
            std::mem::take(&mut *guard).into_values().collect()
        };

        for session in drained {
            {
                let mut ctrl = session.control.lock().await;
                ctrl.cancel_gen = ctrl.cancel_gen.saturating_add(1);
                let _ = session.cancel_tx.send(ctrl.cancel_gen);
            }
            if let Ok(mut stack) =
                tokio::time::timeout(SESSION_TEARDOWN_TIMEOUT, session.stack.lock()).await
            {
                let _ = stack.coordinator.tools().shutdown_confined_tools().await;
                let _ = stack.tool_host.shutdown_all().await;
            }
        }
    }

    async fn build_live_session(
        &self,
        launch_opts: RuntimeLaunchOptions,
        parent_session_id: Option<String>,
    ) -> Result<Arc<LiveAcpSession>, AcpError> {
        let (event_tx, _) = broadcast::channel::<EngineEvent>(DEFAULT_EVENT_CHANNEL_CAPACITY);
        let approval_channel = make_approval_channel(launch_opts.auto_approve);

        let stack = build_runtime_stack(
            &self.cfg,
            &launch_opts,
            approval_channel,
            Some(event_tx.clone()),
            None,
        )
        .await
        .map_err(|err| map_runtime_build_error(launch_opts.session_id, err))?;

        let canonical_id = format!("sess-{}", stack.session_id.as_u64());
        let (cancel_tx, _) = watch::channel(0u64);

        Ok(Arc::new(LiveAcpSession {
            canonical_id,
            parent_session_id,
            stack: Mutex::new(stack),
            event_tx,
            cancel_tx,
            control: Mutex::new(SessionControlState {
                last_run_id: 0,
                last_turn_id: 0,
                cancel_gen: 0,
                pending_steering: Vec::new(),
                cancelled_runs: Vec::new(),
            }),
            launch_opts,
        }))
    }
}

#[async_trait]
impl AcpSessionBackend for LiveAcpBackend {
    async fn new_session(&self, params: NewSessionParams) -> Result<NewSessionResult, AcpError> {
        let mut launch_opts = self.base_opts.clone();
        launch_opts.session_id = None;

        if let Some(cwd) = params
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            launch_opts.workspace = PathBuf::from(cwd);
        }

        if let Some(model) = params
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let (kind, _, _) = parse_model_target(model);
            if let Some(k) = kind {
                launch_opts.provider_override = Some(k.as_str().to_owned());
            }
            launch_opts.model_override = Some(model.to_owned());
        }

        let session = self.build_live_session(launch_opts, None).await?;
        let (branch_id, lease_epoch) = {
            let stack = session.stack.lock().await;
            (
                stack.branch_id.as_u64(),
                stack.coordinator.writer_lease_epoch().as_u64(),
            )
        };

        let key = session.canonical_id.clone();
        self.sessions.lock().await.insert(key.clone(), session);

        Ok(NewSessionResult {
            session_id: key,
            branch_id,
            lease_epoch,
        })
    }

    async fn load_session(&self, params: LoadSessionParams) -> Result<LoadSessionResult, AcpError> {
        let numeric_id = parse_numeric_session_id(&params.session_id)?;
        let canonical = format!("sess-{numeric_id}");

        if let Ok(existing) = self.lookup_session(&params.session_id).await {
            let stack = existing.stack.lock().await;
            return Ok(LoadSessionResult {
                session_id: existing.canonical_id.clone(),
                branch_id: stack.branch_id.as_u64(),
                lease_epoch: stack.coordinator.writer_lease_epoch().as_u64(),
                loaded: true,
            });
        }

        let mut launch_opts = self.base_opts.clone();
        launch_opts.session_id = Some(numeric_id);
        if let Some(cwd) = params
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            launch_opts.workspace = PathBuf::from(cwd);
        }

        let session = self.build_live_session(launch_opts, None).await?;
        let (branch_id, lease_epoch) = {
            let stack = session.stack.lock().await;
            (
                stack.branch_id.as_u64(),
                stack.coordinator.writer_lease_epoch().as_u64(),
            )
        };

        self.sessions.lock().await.insert(canonical.clone(), session);

        Ok(LoadSessionResult {
            session_id: canonical,
            branch_id,
            lease_epoch,
            loaded: true,
        })
    }

    async fn fork_session(&self, params: ForkSessionParams) -> Result<ForkSessionResult, AcpError> {
        let parent = self.lookup_session(&params.session_id).await?;
        let mut fork_opts = parent.launch_opts.clone();
        fork_opts.session_id = None;

        let forked = self
            .build_live_session(fork_opts, Some(parent.canonical_id.clone()))
            .await?;
        let (branch_id, lease_epoch) = {
            let stack = forked.stack.lock().await;
            (
                stack.branch_id.as_u64(),
                stack.coordinator.writer_lease_epoch().as_u64(),
            )
        };

        let new_id = forked.canonical_id.clone();
        let parent_id = forked
            .parent_session_id
            .clone()
            .unwrap_or_else(|| params.session_id.clone());
        self.sessions.lock().await.insert(new_id.clone(), forked);

        Ok(ForkSessionResult {
            session_id: new_id,
            parent_session_id: parent_id,
            branch_id,
            lease_epoch,
        })
    }

    async fn prompt(
        &self,
        params: PromptParams,
        event_tx: mpsc::Sender<EngineEvent>,
    ) -> Result<PromptResult, AcpError> {
        let session = self.lookup_session(&params.session_id).await?;
        let mut prompt_text = params.combined_text();

        // Drain any steering notes submitted ahead of this turn.
        let steering_notes = {
            let mut ctrl = session.control.lock().await;
            std::mem::take(&mut ctrl.pending_steering)
        };
        if !steering_notes.is_empty() {
            let prefix = steering_notes
                .into_iter()
                .map(|s| format!("[steering] {s}"))
                .collect::<Vec<_>>()
                .join("\n");
            if prompt_text.is_empty() {
                prompt_text = prefix;
            } else {
                prompt_text = format!("{prefix}\n\n{prompt_text}");
            }
        }

        let mut cancel_rx = session.cancel_tx.subscribe();
        let start_cancel_gen = *cancel_rx.borrow();
        let mut coord_rx = session.event_tx.subscribe();

        let mut stack = session.stack.lock().await;
        let redactor = stack.redactor.clone();
        let sid = stack.session_id;

        let saw_text_delta = Arc::new(AtomicBool::new(false));
        let saw_text_for_fwd = Arc::clone(&saw_text_delta);
        let redactor_for_fwd = redactor.clone();
        let fwd_tx = event_tx.clone();
        let (done_tx, mut done_rx) = oneshot::channel::<()>();

        let forwarder = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    res = coord_rx.recv() => {
                        match res {
                            Ok(ev) => {
                                if matches!(&ev, EngineEvent::AssistantTextDelta { delta, .. } if !delta.is_empty()) {
                                    saw_text_for_fwd.store(true, Ordering::Release);
                                }
                                let is_terminal = matches!(ev, EngineEvent::TurnCompleted { .. });
                                let clean = scrub_engine_event(&redactor_for_fwd, ev);
                                if fwd_tx.send(clean).await.is_err() {
                                    break;
                                }
                                if is_terminal {
                                    break;
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                    _ = &mut done_rx => {
                        while let Ok(ev) = coord_rx.try_recv() {
                            if matches!(&ev, EngineEvent::AssistantTextDelta { delta, .. } if !delta.is_empty()) {
                                saw_text_for_fwd.store(true, Ordering::Release);
                            }
                            let clean = scrub_engine_event(&redactor_for_fwd, ev);
                            if fwd_tx.send(clean).await.is_err() {
                                break;
                            }
                        }
                        break;
                    }
                }
            }
        });

        let turn_outcome = tokio::select! {
            biased;
            _ = wait_for_cancel(&mut cancel_rx, start_cancel_gen) => None,
            res = stack.coordinator.run_turn(&prompt_text) => Some(res),
        };

        let _ = done_tx.send(());
        let _ = forwarder.await;

        match turn_outcome {
            None => {
                let (run_id, turn_id) = {
                    let ctrl = session.control.lock().await;
                    (ctrl.last_run_id.max(1), ctrl.last_turn_id.max(1))
                };
                let _ = event_tx
                    .send(EngineEvent::TurnCompleted {
                        session_id: sid,
                        run_id: RunId::new(run_id),
                        turn_id: TurnId::new(turn_id),
                        finish_reason: ProviderFinishReason::Cancelled,
                    })
                    .await;
                Ok(PromptResult {
                    stop_reason: "cancelled".to_owned(),
                    run_id,
                    turn_id,
                })
            }
            Some(Ok(summary)) => {
                let run_id = summary.run_id.as_u64();
                let turn_id = summary.turn_id.as_u64();
                {
                    let mut ctrl = session.control.lock().await;
                    ctrl.last_run_id = run_id;
                    ctrl.last_turn_id = turn_id;
                }

                // Fallback emission if a provider completed without emitting streaming deltas.
                if !saw_text_delta.load(Ordering::Acquire) && !summary.final_text.is_empty() {
                    let clean_text = scrub_with_redactor(&redactor, &summary.final_text);
                    let _ = event_tx
                        .send(EngineEvent::AssistantTextDelta {
                            session_id: sid,
                            turn_id: summary.turn_id,
                            delta: clean_text,
                        })
                        .await;
                }

                Ok(PromptResult {
                    stop_reason: finish_reason_to_stop_reason(summary.finish_reason).to_owned(),
                    run_id,
                    turn_id,
                })
            }
            Some(Err(err)) => {
                let clean_msg = scrub_with_redactor(&redactor, &err.to_string());
                let _ = event_tx
                    .send(EngineEvent::Error {
                        code: "TURN_ERROR".to_owned(),
                        message: clean_msg.clone(),
                    })
                    .await;
                Err(AcpError::Io(clean_msg))
            }
        }
    }

    async fn steer(&self, params: SteeringParams) -> Result<SteeringResult, AcpError> {
        let session = self.lookup_session(&params.session_id).await?;
        let run_id = {
            let mut ctrl = session.control.lock().await;
            ctrl.pending_steering.push(params.text);
            params.run_id.unwrap_or_else(|| ctrl.last_run_id.max(1))
        };
        Ok(SteeringResult {
            accepted: true,
            session_id: params.session_id,
            run_id,
        })
    }

    async fn cancel(&self, params: CancelParams) -> Result<CancelResult, AcpError> {
        let session = self.lookup_session(&params.session_id).await?;
        {
            let mut ctrl = session.control.lock().await;
            let run_id = params.run_id.unwrap_or_else(|| ctrl.last_run_id.max(1));
            ctrl.cancelled_runs.push((run_id, params.reason));
            ctrl.cancel_gen = ctrl.cancel_gen.saturating_add(1);
            let _ = session.cancel_tx.send(ctrl.cancel_gen);
        }
        Ok(CancelResult {
            cancelled: true,
            session_id: params.session_id,
        })
    }
}

/// Run the ACP JSON-RPC 2.0 IDE server over `tokio::io::stdin()` / `tokio::io::stdout()`.
///
/// Stdout is exclusively dedicated to newline-delimited JSON-RPC 2.0 frames.
pub async fn run_acp_stdio_server(cfg: OmsNextConfig, opts: RuntimeLaunchOptions) -> OmsResult<()> {
    let backend = Arc::new(LiveAcpBackend::new(cfg, opts));
    let mut server = AcpServer::new(Arc::clone(&backend));
    let reader = tokio::io::BufReader::new(tokio::io::stdin());
    let writer = tokio::io::stdout();

    let serve_res = server.serve(reader, writer).await;
    backend.shutdown_all().await;

    serve_res.map_err(|e| format!("ACP server error: {e}"))
}

fn make_approval_channel(auto_approve: bool) -> Arc<dyn TrustedApprovalChannel> {
    if auto_approve {
        Arc::new(AutoApproveTrustedChannel)
    } else {
        Arc::new(DenyAllApprovalChannel::default())
    }
}

fn parse_numeric_session_id(raw: &str) -> Result<u64, AcpError> {
    let trimmed = raw.trim();
    let num_str = trimmed
        .strip_prefix("sess-")
        .or_else(|| trimmed.strip_prefix("session:"))
        .or_else(|| trimmed.strip_prefix("session-"))
        .unwrap_or(trimmed);
    let parsed = num_str.parse::<u64>().map_err(|_| {
        AcpError::InvalidParams(format!(
            "invalid session_id `{raw}` (expected `sess-<n>` or numeric session ID)"
        ))
    })?;
    if parsed == 0 {
        return Err(AcpError::InvalidParams(
            "session_id must be a positive integer".to_owned(),
        ));
    }
    Ok(parsed)
}

fn map_runtime_build_error(requested_session_id: Option<u64>, err: String) -> AcpError {
    if let Some(sid) = requested_session_id {
        let lower = err.to_ascii_lowercase();
        if lower.contains("not found") || lower.contains("sessionnotfound") {
            return AcpError::SessionNotFound(format!("sess-{sid}"));
        }
    }
    AcpError::Io(err)
}

fn finish_reason_to_stop_reason(reason: ProviderFinishReason) -> &'static str {
    match reason {
        ProviderFinishReason::Stop => "end_turn",
        ProviderFinishReason::ToolCalls => "tool_use",
        ProviderFinishReason::Length => "max_tokens",
        ProviderFinishReason::ContentFilter => "content_filter",
        ProviderFinishReason::Refusal => "refusal",
        ProviderFinishReason::Cancelled => "cancelled",
        ProviderFinishReason::Error => "error",
    }
}

fn scrub_engine_event(redactor: &StreamingLiteralRedactor, event: EngineEvent) -> EngineEvent {
    match event {
        EngineEvent::AssistantTextDelta {
            session_id,
            turn_id,
            delta,
        } => EngineEvent::AssistantTextDelta {
            session_id,
            turn_id,
            delta: scrub_with_redactor(redactor, &delta),
        },
        EngineEvent::ToolProgress(mut update) => {
            update.message = scrub_with_redactor(redactor, &update.message);
            EngineEvent::ToolProgress(update)
        }
        EngineEvent::ToolCallFinished {
            session_id,
            turn_id,
            mut result,
        } => {
            result.outcome = match result.outcome {
                ToolOutcome::Completed { mut output } => {
                    for block in &mut output.content_blocks {
                        if let ContentBlock::Text { text } = block {
                            *text = scrub_with_redactor(redactor, text);
                        }
                    }
                    ToolOutcome::Completed { output }
                }
                ToolOutcome::Failed {
                    error_code,
                    message,
                    retryable,
                } => ToolOutcome::Failed {
                    error_code,
                    message: scrub_with_redactor(redactor, &message),
                    retryable,
                },
                ToolOutcome::Denied {
                    reason,
                    hard_denial,
                } => ToolOutcome::Denied {
                    reason: scrub_with_redactor(redactor, &reason),
                    hard_denial,
                },
                ToolOutcome::Cancelled {
                    reason,
                    non_execution_proven,
                } => ToolOutcome::Cancelled {
                    reason: scrub_with_redactor(redactor, &reason),
                    non_execution_proven,
                },
                ToolOutcome::OutcomeUnknown {
                    reason,
                    last_observed_state,
                } => ToolOutcome::OutcomeUnknown {
                    reason: scrub_with_redactor(redactor, &reason),
                    last_observed_state,
                },
            };
            EngineEvent::ToolCallFinished {
                session_id,
                turn_id,
                result,
            }
        }
        EngineEvent::HostUiRequested(req) => {
            let scrubbed = match req {
                HostUiRequest::SelectOption {
                    request_id,
                    prompt,
                    options,
                } => HostUiRequest::SelectOption {
                    request_id,
                    prompt: scrub_with_redactor(redactor, &prompt),
                    options: options
                        .into_iter()
                        .map(|o| scrub_with_redactor(redactor, &o))
                        .collect(),
                },
                HostUiRequest::PromptInput {
                    request_id,
                    prompt,
                    placeholder,
                } => HostUiRequest::PromptInput {
                    request_id,
                    prompt: scrub_with_redactor(redactor, &prompt),
                    placeholder: placeholder.map(|p| scrub_with_redactor(redactor, &p)),
                },
                HostUiRequest::Notify {
                    request_id,
                    title,
                    body,
                } => HostUiRequest::Notify {
                    request_id,
                    title: scrub_with_redactor(redactor, &title),
                    body: scrub_with_redactor(redactor, &body),
                },
            };
            EngineEvent::HostUiRequested(scrubbed)
        }
        EngineEvent::Warning { code, message } => EngineEvent::Warning {
            code,
            message: scrub_with_redactor(redactor, &message),
        },
        EngineEvent::Error { code, message } => EngineEvent::Error {
            code,
            message: scrub_with_redactor(redactor, &message),
        },
        other => other,
    }
}

async fn wait_for_cancel(cancel_rx: &mut watch::Receiver<u64>, start_gen: u64) {
    if *cancel_rx.borrow() != start_gen {
        return;
    }
    while cancel_rx.changed().await.is_ok() {
        if *cancel_rx.borrow() != start_gen {
            return;
        }
    }
}
