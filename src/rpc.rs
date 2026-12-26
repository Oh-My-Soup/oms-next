//! Headless JSON-line RPC stdio server frontend for `oms-next` (`#[cfg(feature = "frontend-rpc")]`).
//!
//! Serves bidirectional newline-delimited JSON-line frames strictly over stdin/stdout (never
//! writing diagnostics to stdout), managing durable SQLite WAL sessions, isolated `R16`
//! `permission.request` / `permission.respond` approval gating via [`oms_frontend_rpc::RpcPermissionGate`],
//! redacted outbound `EngineEvent` streaming, cooperative cancellation, and graceful teardown.

#![forbid(unsafe_code)]

mod config_notes;
mod event_scrub;
mod handlers;
#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Mutex as StdMutex, PoisonError,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::Duration,
};

use oms_contracts::{EffortPolicy, ModelPresetName, RunId, SessionId, ThinkingEffort, TurnId};
use oms_frontend_rpc::{
    RpcContext, RpcError, RpcErrorCode, RpcExecutionMode, RpcServer, RpcTodoItem, StreamingBehavior,
};
use oms_runtime::{AutoApproveTrustedChannel, RuntimeError, TurnSummary};
use oms_sdk::{CancelSignal, TrustedApprovalChannel};
use oms_security_runtime::StreamingLiteralRedactor;
use tokio::{
    sync::{Mutex, broadcast, oneshot, watch},
    task::JoinSet,
};

use crate::{
    config::{ExecutionModeChoice, OmsNextConfig, OmsResult},
    ops::print_notices,
    runtime_stack::{
        ActiveRuntimeStack, Client, MeshKeeper, RuntimeLaunchOptions, SESSION_SAVE_LIMIT,
        StackError, StackRole, build_runtime_stack, scrub_with_redactor,
    },
    termination::interrupted,
};

const TURN_END_LIMIT: Duration = Duration::from_secs(2);
const TOOLS_END_LIMIT: Duration = Duration::from_secs(1);
const MAX_QUEUED_FOLLOW_UPS: usize = 64;

/// Lock-free / non-blocking session metadata kept outside the turn mutex so `abort`, `follow_up`,
/// and `session.info` never block behind an active turn.
struct RpcSessionMeta {
    session_id: SessionId,
    branch_id: AtomicU64,
    lease_epoch: AtomicU64,
    cancel_slot: StdMutex<Option<watch::Sender<bool>>>,
    follow_ups: StdMutex<VecDeque<String>>,
    last_run_id: AtomicU64,
    last_turn_id: AtomicU64,
    retry_attempts: AtomicU32,
    mode: StdMutex<RpcExecutionMode>,
    model: StdMutex<String>,
    effort: StdMutex<EffortPolicy>,
    active_preset: StdMutex<Option<ModelPresetName>>,
    label: StdMutex<Option<String>>,
    pinned: AtomicBool,
    todos: StdMutex<Vec<RpcTodoItem>>,
}

impl RpcSessionMeta {
    fn is_streaming(&self) -> bool {
        self.cancel_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    fn cancel_turn(&self) -> bool {
        let slot = self
            .cancel_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(cancel) = slot.as_ref() {
            cancel.send_replace(true);
        }
        slot.is_some()
    }

    fn enqueue_follow_up(&self, text: &str) -> Result<usize, RpcError> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(RpcError::invalid_params("follow-up text must not be empty"));
        }
        let mut queue = self
            .follow_ups
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if queue.len() >= MAX_QUEUED_FOLLOW_UPS {
            return Err(RpcError::limit_exceeded("follow-up queue capacity reached"));
        }
        queue.push_back(trimmed.to_owned());
        Ok(queue.len())
    }

    /// Atomically inspect `cancel_slot` and enqueue a prompt behind the running turn while holding
    /// `cancel_slot` (strict lock order: `cancel_slot` -> queue), closing the TOCTOU window with
    /// [`Self::pop_follow_up_or_clear_streaming`]. Returns the length of the queue, or `None` if no
    /// turn is running.
    fn try_enqueue_streaming_prompt(
        &self,
        behavior: Option<StreamingBehavior>,
        text: &str,
    ) -> Result<Option<usize>, RpcError> {
        let slot = self
            .cancel_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if slot.is_none() {
            return Ok(None);
        }
        match behavior {
            // The engine reads no input during a turn.
            Some(StreamingBehavior::Steer) => Err(RpcError::protocol(
                RpcErrorCode::NotSupported,
                "a running turn cannot be steered; use `follow_up`, or `abort` it first",
            )),
            Some(StreamingBehavior::FollowUp) => self.enqueue_follow_up(text).map(Some),
            None => Err(RpcError::session_busy(format!(
                "session #{} already has an active turn; specify `streaming_behavior` `follow_up`",
                self.session_id.as_u64()
            ))),
        }
    }

    /// Pop the next queued follow-up prompt while `cancel_slot` remains active, or atomically
    /// clear `cancel_slot` when the queue is empty so no concurrent streaming `follow_up` can be
    /// stranded after the active turn yields.
    fn pop_follow_up_or_clear_streaming(&self) -> Option<String> {
        let mut slot = self
            .cancel_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut queue = self
            .follow_ups
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(next) = queue.pop_front() {
            Some(next)
        } else {
            *slot = None;
            None
        }
    }

    fn set_preset(&self, preset: Option<ModelPresetName>) {
        *self
            .active_preset
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = preset;
    }

    /// Take over what the client gave the session from the runtime that this one replaces.
    fn take_over(&self, old: &Self) {
        self.take_follow_ups(old);
        for (new, old) in [
            (&self.last_run_id, &old.last_run_id),
            (&self.last_turn_id, &old.last_turn_id),
        ] {
            new.store(old.load(Ordering::Acquire), Ordering::Release);
        }
        self.retry_attempts.store(
            old.retry_attempts.load(Ordering::Acquire),
            Ordering::Release,
        );
        self.pinned
            .store(old.pinned.load(Ordering::Acquire), Ordering::Release);
        self.active_preset
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone_from(
                &old.active_preset
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
            );
        self.todos
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone_from(&old.todos.lock().unwrap_or_else(PoisonError::into_inner));
    }

    /// Move the follow-ups that wait in `old` behind those of this session.
    fn take_follow_ups(&self, old: &Self) {
        let mut waiting = std::mem::take(
            &mut *old
                .follow_ups
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        self.follow_ups
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .append(&mut waiting);
    }
}

struct LiveRpcSession {
    meta: Arc<RpcSessionMeta>,
    stack: Mutex<Option<ActiveRuntimeStack>>,
    /// What the session was built from, with the settings of its workspace.
    cfg: OmsNextConfig,
    launch_opts: RuntimeLaunchOptions,
}

/// Live [`oms_frontend_rpc::RpcRuntimeHost`] backed by real `oms-next` [`ActiveRuntimeStack`]
/// sessions and the isolated `R16` [`oms_frontend_rpc::RpcPermissionGate`].
pub(crate) struct LiveRpcHost {
    cfg: OmsNextConfig,
    config_path: Option<PathBuf>,
    base_opts: RuntimeLaunchOptions,
    sessions: Mutex<BTreeMap<SessionId, Arc<LiveRpcSession>>>,
    active_session: Mutex<Option<SessionId>>,
    fork_lock: Mutex<()>,
    /// Held while a session is opened, changed, or deleted, so that no request undoes another.
    change_lock: Mutex<()>,
}

impl LiveRpcHost {
    /// Construct a new live RPC host with the loaded configuration and launch options.
    pub(crate) fn new(
        cfg: OmsNextConfig,
        config_path: Option<PathBuf>,
        base_opts: RuntimeLaunchOptions,
    ) -> Self {
        Self {
            cfg,
            config_path,
            base_opts,
            sessions: Mutex::new(BTreeMap::new()),
            active_session: Mutex::new(None),
            fork_lock: Mutex::new(()),
            change_lock: Mutex::new(()),
        }
    }

    /// Cancel all in-flight turns and tear down every live session cleanly.
    pub(crate) async fn shutdown_all(&self) {
        let drained: Vec<Arc<LiveRpcSession>> = {
            let mut guard = self.sessions.lock().await;
            std::mem::take(&mut *guard).into_values().collect()
        };
        for session in &drained {
            session.meta.cancel_turn();
        }
        let mut closing: JoinSet<()> = drained.into_iter().map(close_rpc_session).collect();
        while closing.join_next().await.is_some() {}
    }

    async fn build_live_session(
        &self,
        mut launch_opts: RuntimeLaunchOptions,
        ctx: &RpcContext,
        label: Option<String>,
    ) -> Result<Arc<LiveRpcSession>, RpcError> {
        let approval_channel: Arc<dyn TrustedApprovalChannel> = if launch_opts.auto_approve {
            Arc::new(AutoApproveTrustedChannel)
        } else {
            // Strict `R16` isolation: every capability approval passes exclusively through
            // `RpcPermissionGate` (`permission.request` / `permission.respond`), never dialogs.
            ctx.permission_gate()
        };

        let mut cfg = self.cfg.clone();
        let mut notices =
            cfg.sanitize_workspace_config(self.config_path.as_deref(), &launch_opts.workspace);
        match cfg.apply_project_config(&launch_opts.workspace) {
            Ok(report) => notices.extend(report.notices()),
            Err(error) => return Err(RpcError::invalid_params(error)),
        }
        if let Some(yolo_notice) = launch_opts.config_yolo_notice(&cfg) {
            notices.push(yolo_notice.to_owned());
        }
        if !notices.is_empty() {
            print_notices(&notices);
        }

        let stack = build_runtime_stack(
            &cfg,
            &launch_opts,
            approval_channel,
            None,
            None,
            StackRole::Main(&MeshKeeper::default(), Client::Ide),
        )
        .await
        .map_err(|error| match error {
            StackError::SessionNotFound(msg) => RpcError::session_not_found(msg),
            StackError::BranchNotFound(msg) => RpcError::invalid_params(msg),
            other => RpcError::internal(String::from(other)),
        })?;
        print_notices(&stack.skipped_notices);
        launch_opts.routing = stack.routing.clone();

        let session_id = stack.session_id;
        let branch_id = stack.branch_id.as_u64();
        let lease_epoch = stack.coordinator.writer_lease_epoch().as_u64();
        let mode = rpc_mode_from_choice(launch_opts.mode_override.unwrap_or(cfg.mode));
        let model = stack.provider_spec.model_id.clone();
        let effort = effort_policy_from_str(&stack.provider_spec.thinking_effort);

        let meta = Arc::new(RpcSessionMeta {
            session_id,
            branch_id: AtomicU64::new(branch_id),
            lease_epoch: AtomicU64::new(lease_epoch),
            cancel_slot: StdMutex::new(None),
            follow_ups: StdMutex::new(VecDeque::new()),
            last_run_id: AtomicU64::new(0),
            last_turn_id: AtomicU64::new(0),
            retry_attempts: AtomicU32::new(0),
            mode: StdMutex::new(mode),
            model: StdMutex::new(model),
            effort: StdMutex::new(effort),
            active_preset: StdMutex::new(None),
            label: StdMutex::new(label),
            pinned: AtomicBool::new(false),
            todos: StdMutex::new(Vec::new()),
        });

        Ok(Arc::new(LiveRpcSession {
            meta,
            stack: Mutex::new(Some(stack)),
            cfg,
            launch_opts,
        }))
    }

    /// The open session `requested`, or else the active one. `None` if no session is active.
    async fn open_session(
        &self,
        requested: Option<SessionId>,
    ) -> Result<Option<Arc<LiveRpcSession>>, RpcError> {
        let target = match requested {
            Some(sid) => Some(sid),
            None => *self.active_session.lock().await,
        };
        let Some(sid) = target else {
            return Ok(None);
        };
        let open = self.sessions.lock().await.get(&sid).cloned();
        if open.is_none() && requested.is_some() {
            return Err(RpcError::session_not_found(format!(
                "session #{} is not open",
                sid.as_u64()
            )));
        }
        Ok(open)
    }

    async fn resolve_session(
        &self,
        requested: Option<SessionId>,
        ctx: &RpcContext,
        auto_create: bool,
    ) -> Result<Arc<LiveRpcSession>, RpcError> {
        if let Some(open) = self.open_session(requested).await? {
            return Ok(open);
        }
        if !auto_create {
            return Err(RpcError::session_not_found(
                "no active RPC session; call `session.new` or `session.resume` first",
            ));
        }
        let _changing = self.change_lock.lock().await;
        // Another prompt may have opened one in the meantime.
        if let Some(open) = self.open_session(requested).await? {
            return Ok(open);
        }
        let session = self
            .build_live_session(self.base_opts.clone(), ctx, None)
            .await?;
        let sid = session.meta.session_id;
        self.sessions.lock().await.insert(sid, Arc::clone(&session));
        *self.active_session.lock().await = Some(sid);
        Ok(session)
    }

    /// Restart the runtime of a session with the options that `change` sets. If the new runtime
    /// does not start, the old one goes on.
    async fn rebuild_session(
        &self,
        requested: Option<SessionId>,
        ctx: &RpcContext,
        change: impl FnOnce(&OmsNextConfig, &mut RuntimeLaunchOptions) -> Result<(), RpcError> + Send,
    ) -> Result<Arc<LiveRpcSession>, RpcError> {
        // Two changes at once must build on each other, so the options are read under the lock.
        let _changing = self.change_lock.lock().await;
        let existing = self.resolve_session(requested, ctx, false).await?;
        let mut next_opts = existing.launch_opts.clone();
        next_opts.session_id = Some(existing.meta.session_id.as_u64());
        next_opts.branch_id = Some(existing.meta.branch_id.load(Ordering::Acquire));
        next_opts.require_existing_session = true;
        change(&existing.cfg, &mut next_opts)?;
        self.replace_session(&existing, next_opts, ctx).await
    }

    /// Put a runtime with `next_opts` in the place of `existing`. The caller holds `change_lock`.
    async fn replace_session(
        &self,
        existing: &Arc<LiveRpcSession>,
        next_opts: RuntimeLaunchOptions,
        ctx: &RpcContext,
    ) -> Result<Arc<LiveRpcSession>, RpcError> {
        let label = existing
            .meta
            .label
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let rebuilt = self.build_live_session(next_opts, ctx, label).await?;
        rebuilt.meta.take_over(&existing.meta);
        self.sessions
            .lock()
            .await
            .insert(rebuilt.meta.session_id, Arc::clone(&rebuilt));

        existing.meta.cancel_turn();
        close_rpc_session(Arc::clone(existing)).await;
        // A client can have queued more until the old turn ended.
        rebuilt.meta.take_follow_ups(&existing.meta);
        Ok(rebuilt)
    }
}

struct CancelSlotGuard {
    meta: Arc<RpcSessionMeta>,
}

impl Drop for CancelSlotGuard {
    fn drop(&mut self) {
        *self
            .meta
            .cancel_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }
}

async fn forward_rpc_events(
    mut events: broadcast::Receiver<oms_contracts::EngineEvent>,
    mut done: oneshot::Receiver<()>,
    ctx: RpcContext,
    redactor: StreamingLiteralRedactor,
) {
    let mut scrubber = event_scrub::RpcStreamEventScrubber::new(redactor);
    loop {
        tokio::select! {
            biased;
            received = events.recv() => match received {
                Ok(event) => {
                    for safe in scrubber.process(event) {
                        if ctx.emit_engine_event(&safe).await.is_err() {
                            return;
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            },
            _ = &mut done => break,
        }
    }
    while let Ok(event) = events.try_recv() {
        for safe in scrubber.process(event) {
            if ctx.emit_engine_event(&safe).await.is_err() {
                return;
            }
        }
    }
    for safe in scrubber.finish() {
        if ctx.emit_engine_event(&safe).await.is_err() {
            return;
        }
    }
}

async fn execute_single_rpc_turn(
    session: &LiveRpcSession,
    stack: &mut ActiveRuntimeStack,
    prompt_text: String,
    ctx: &RpcContext,
) -> Result<TurnSummary, RpcError> {
    let (cancel_tx, cancel_signal) = CancelSignal::channel();
    *session
        .meta
        .cancel_slot
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(cancel_tx);

    let (done_tx, done_rx) = oneshot::channel::<()>();
    let forwarder = tokio::spawn(forward_rpc_events(
        stack.coordinator.subscribe_events(),
        done_rx,
        ctx.clone(),
        stack.redactor.clone(),
    ));

    let result = stack.run_turn(&prompt_text, cancel_signal).await;
    session.meta.lease_epoch.store(
        stack.coordinator.writer_lease_epoch().as_u64(),
        Ordering::Release,
    );
    #[expect(
        clippy::let_underscore_must_use,
        reason = "a closed receiver means the event forwarder already exited"
    )]
    let _ = done_tx.send(());
    #[expect(
        clippy::let_underscore_must_use,
        reason = "join errors on forwarder teardown do not override the turn outcome"
    )]
    let _ = forwarder.await;

    match result {
        Ok(summary) => {
            session
                .meta
                .last_run_id
                .store(summary.run_id.as_u64(), Ordering::Release);
            session
                .meta
                .last_turn_id
                .store(summary.turn_id.as_u64(), Ordering::Release);
            Ok(summary)
        }
        Err(RuntimeError::Cancelled) => Err(RpcError::cancelled("turn cancelled")),
        Err(error) => {
            let clean = scrub_with_redactor(&stack.redactor, &error.to_string());
            Err(RpcError::internal(ctx.redact_str(&clean)))
        }
    }
}

async fn drain_queued_follow_ups(
    session: &LiveRpcSession,
    stack: &mut ActiveRuntimeStack,
    ctx: &RpcContext,
    mut summary: TurnSummary,
) -> Result<TurnSummary, RpcError> {
    while let Some(next_follow_up) = session.meta.pop_follow_up_or_clear_streaming() {
        summary = execute_single_rpc_turn(session, stack, next_follow_up, ctx).await?;
    }
    Ok(summary)
}

async fn run_live_rpc_turn(
    session: &LiveRpcSession,
    prompt_text: String,
    ctx: &RpcContext,
) -> Result<TurnSummary, RpcError> {
    let mut guard = session.stack.lock().await;
    let Some(stack) = guard.as_mut() else {
        return Err(RpcError::session_not_found(format!(
            "session #{} is closed",
            session.meta.session_id.as_u64()
        )));
    };
    let _cancel_guard = CancelSlotGuard {
        meta: Arc::clone(&session.meta),
    };
    let summary = execute_single_rpc_turn(session, stack, prompt_text, ctx).await?;
    drain_queued_follow_ups(session, stack, ctx, summary).await
}

async fn close_rpc_session(session: Arc<LiveRpcSession>) {
    if let Ok(mut guard) = tokio::time::timeout(TURN_END_LIMIT, session.stack.lock()).await {
        if let Some(stack) = guard.take() {
            let redactor = stack.redactor.clone();
            let report = stack.close().await;
            let notices: Vec<String> = report
                .notices()
                .iter()
                .map(|notice| scrub_with_redactor(&redactor, notice))
                .collect();
            print_notices(&notices);
        }
    }
}

const fn rpc_mode_from_choice(choice: ExecutionModeChoice) -> RpcExecutionMode {
    match choice {
        ExecutionModeChoice::Plan => RpcExecutionMode::Plan,
        ExecutionModeChoice::Explore => RpcExecutionMode::ReadOnly,
        ExecutionModeChoice::Normal => RpcExecutionMode::Default,
    }
}

fn choice_from_rpc_mode(mode: RpcExecutionMode) -> Result<ExecutionModeChoice, RpcError> {
    match mode {
        RpcExecutionMode::Plan => Ok(ExecutionModeChoice::Plan),
        RpcExecutionMode::ReadOnly => Ok(ExecutionModeChoice::Explore),
        RpcExecutionMode::Default => Ok(ExecutionModeChoice::Normal),
        RpcExecutionMode::Fast | RpcExecutionMode::Slow => Err(RpcError::protocol(
            RpcErrorCode::NotSupported,
            "the modes `fast` and `slow` are not supported; use `model.set` or `effort.set`",
        )),
    }
}

fn effort_policy_from_str(raw: &str) -> EffortPolicy {
    if raw.eq_ignore_ascii_case("auto") {
        EffortPolicy::Auto
    } else {
        raw.parse::<ThinkingEffort>()
            .map_or(EffortPolicy::Auto, EffortPolicy::Persistent)
    }
}

fn current_run_and_turn(meta: &RpcSessionMeta) -> (RunId, TurnId) {
    (
        RunId::new(meta.last_run_id.load(Ordering::Acquire).max(1)),
        TurnId::new(meta.last_turn_id.load(Ordering::Acquire).max(1)),
    )
}

/// Run the headless JSON-line RPC server over `tokio::io::stdin()` / `tokio::io::stdout()`.
///
/// Stdout is strictly reserved for redacted JSON-line RPC frames.
pub async fn run_rpc_stdio_server(
    cfg: OmsNextConfig,
    config_path: Option<PathBuf>,
    opts: RuntimeLaunchOptions,
) -> OmsResult<()> {
    let host = Arc::new(LiveRpcHost::new(cfg, config_path, opts));
    let server = RpcServer::new(Arc::clone(&host));
    let reader = tokio::io::BufReader::new(tokio::io::stdin());
    let writer = tokio::io::stdout();

    let message = tokio::select! {
        biased;
        message = interrupted() => message,
        serve_res = async {
            let res = server.serve(reader, writer).await;
            host.shutdown_all().await;
            res
        } => return serve_res.map_err(|error| format!("RPC server error: {error}")),
    };

    #[expect(
        clippy::let_underscore_must_use,
        reason = "the process is terminating on interrupt signal"
    )]
    let _ = tokio::time::timeout(
        TURN_END_LIMIT + SESSION_SAVE_LIMIT + TOOLS_END_LIMIT,
        host.shutdown_all(),
    )
    .await;
    Err(message)
}
