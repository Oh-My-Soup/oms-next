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
use oms_frontend_rpc::{RpcContext, RpcError, RpcExecutionMode, RpcServer, RpcTodoItem};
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
const MAX_QUEUED_STEERING: usize = 64;
const MAX_QUEUED_FOLLOW_UPS: usize = 64;

/// Lock-free / non-blocking session metadata kept outside the turn mutex so `abort`, `steer`,
/// `follow_up`, and `session.info` never block behind an active turn.
struct RpcSessionMeta {
    session_id: SessionId,
    branch_id: AtomicU64,
    lease_epoch: AtomicU64,
    cancel_slot: StdMutex<Option<watch::Sender<bool>>>,
    steering: StdMutex<VecDeque<String>>,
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

    fn enqueue_steering(&self, text: &str) -> Result<(), RpcError> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(RpcError::invalid_params("steering text must not be empty"));
        }
        let mut queue = self.steering.lock().unwrap_or_else(PoisonError::into_inner);
        if queue.len() >= MAX_QUEUED_STEERING {
            return Err(RpcError::limit_exceeded("steering queue capacity reached"));
        }
        queue.push_back(trimmed.to_owned());
        Ok(())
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

    fn drain_steering_prefix(&self, prompt: String) -> String {
        let mut notes = Vec::new();
        {
            let mut queue = self.steering.lock().unwrap_or_else(PoisonError::into_inner);
            while let Some(item) = queue.pop_front() {
                notes.push(format!("[steering] {item}"));
            }
        }
        if notes.is_empty() {
            prompt
        } else if prompt.is_empty() {
            notes.join("\n")
        } else {
            format!("{}\n\n{prompt}", notes.join("\n"))
        }
    }
}

struct LiveRpcSession {
    meta: Arc<RpcSessionMeta>,
    stack: Mutex<Option<ActiveRuntimeStack>>,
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
        let effort = effort_policy_from_str(
            launch_opts
                .thinking_effort_override
                .as_deref()
                .unwrap_or(&cfg.thinking_effort),
        );

        let meta = Arc::new(RpcSessionMeta {
            session_id,
            branch_id: AtomicU64::new(branch_id),
            lease_epoch: AtomicU64::new(lease_epoch),
            cancel_slot: StdMutex::new(None),
            steering: StdMutex::new(VecDeque::new()),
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
            launch_opts,
        }))
    }

    async fn resolve_session(
        &self,
        requested: Option<SessionId>,
        ctx: &RpcContext,
        auto_create: bool,
    ) -> Result<Arc<LiveRpcSession>, RpcError> {
        let target_id = match requested {
            Some(sid) => Some(sid),
            None => *self.active_session.lock().await,
        };
        if let Some(sid) = target_id {
            if let Some(existing) = self.sessions.lock().await.get(&sid).cloned() {
                return Ok(existing);
            }
            if requested.is_some() {
                return Err(RpcError::session_not_found(format!(
                    "session #{} is not open",
                    sid.as_u64()
                )));
            }
        }
        if !auto_create {
            return Err(RpcError::session_not_found(
                "no active RPC session; call `session.new` or `session.resume` first",
            ));
        }
        let session = self
            .build_live_session(self.base_opts.clone(), ctx, None)
            .await?;
        let sid = session.meta.session_id;
        self.sessions.lock().await.insert(sid, Arc::clone(&session));
        *self.active_session.lock().await = Some(sid);
        Ok(session)
    }

    async fn replace_session(
        &self,
        existing: &Arc<LiveRpcSession>,
        next_opts: RuntimeLaunchOptions,
        ctx: &RpcContext,
        mode_override: Option<RpcExecutionMode>,
        selected_model: Option<String>,
        effort_override: Option<EffortPolicy>,
    ) -> Result<Arc<LiveRpcSession>, RpcError> {
        let existing_label = existing
            .meta
            .label
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let rebuilt = self
            .build_live_session(next_opts, ctx, existing_label)
            .await?;
        if let Some(mode) = mode_override {
            *rebuilt
                .meta
                .mode
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = mode;
        }
        if let Some(model) = selected_model {
            *rebuilt
                .meta
                .model
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = model;
        }
        if let Some(effort) = effort_override {
            *rebuilt
                .meta
                .effort
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = effort;
        }
        rebuilt.meta.pinned.store(
            existing.meta.pinned.load(Ordering::Acquire),
            Ordering::Release,
        );
        {
            let todos = existing
                .meta
                .todos
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            *rebuilt
                .meta
                .todos
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = todos;
        }

        let sid = rebuilt.meta.session_id;
        self.sessions.lock().await.insert(sid, Arc::clone(&rebuilt));
        existing.meta.cancel_turn();
        close_rpc_session(Arc::clone(existing)).await;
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
    let effective_prompt = session.meta.drain_steering_prefix(prompt_text);
    let (cancel_tx, cancel_signal) = CancelSignal::channel();
    *session
        .meta
        .cancel_slot
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(cancel_tx);
    let cancel_guard = CancelSlotGuard {
        meta: Arc::clone(&session.meta),
    };

    let (done_tx, done_rx) = oneshot::channel::<()>();
    let forwarder = tokio::spawn(forward_rpc_events(
        stack.coordinator.subscribe_events(),
        done_rx,
        ctx.clone(),
        stack.redactor.clone(),
    ));

    let result = stack.run_turn(&effective_prompt, cancel_signal).await;
    session.meta.lease_epoch.store(
        stack.coordinator.writer_lease_epoch().as_u64(),
        Ordering::Release,
    );
    drop(cancel_guard);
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

pub(super) const fn rpc_mode_from_choice(choice: ExecutionModeChoice) -> RpcExecutionMode {
    match choice {
        ExecutionModeChoice::Plan | ExecutionModeChoice::Prewalk => RpcExecutionMode::Plan,
        ExecutionModeChoice::Explore => RpcExecutionMode::ReadOnly,
        ExecutionModeChoice::Normal | ExecutionModeChoice::Goal => RpcExecutionMode::Default,
    }
}

pub(super) const fn choice_from_rpc_mode(mode: RpcExecutionMode) -> ExecutionModeChoice {
    match mode {
        RpcExecutionMode::Plan => ExecutionModeChoice::Plan,
        RpcExecutionMode::ReadOnly => ExecutionModeChoice::Explore,
        RpcExecutionMode::Default | RpcExecutionMode::Fast | RpcExecutionMode::Slow => {
            ExecutionModeChoice::Normal
        }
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

#[cfg(test)]
#[cfg(feature = "provider-ollama")]
mod tests {
    use oms_frontend_rpc::{
        ConfigGetParams, ModeSetParams, NotesAddParams, NotesClearParams, NotesListParams,
        NotesRemoveParams, RpcExecutionMode, RpcRequest, RpcRequestId, RpcTodoItem, RpcTodoStatus,
        SessionBranchParams, SessionDeleteParams, SessionInfoParams, SessionLabelParams,
        SessionListParams, SessionNewParams, SessionPinParams, TodoClearParams, TodoItemId,
        TodoListParams, TodoSetParams, TodoUpdateParams,
    };
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt as _, BufReader, duplex};

    use super::*;
    use crate::{
        config::{MemoryBackendChoice, ObserverChoice, ToolPackPreset},
        mesh_options::MeshOptions,
        providers::Routing,
        runtime_stack::GoalLaunchBudget,
    };

    fn req_id(num: u32) -> RpcRequestId {
        RpcRequestId::new(format!("req-{num}")).unwrap()
    }

    fn launch_opts(dir: &std::path::Path) -> RuntimeLaunchOptions {
        let workspace = dir.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        RuntimeLaunchOptions {
            workspace,
            data_dir: dir.join("data"),
            explicit_data_dir: true,
            session_id: None,
            branch_id: None,
            require_existing_session: false,
            provider_override: Some("ollama".to_owned()),
            model_override: Some("test-model".to_owned()),
            endpoint_override: Some("http://127.0.0.1:1".to_owned()),
            thinking_effort_override: None,
            routing: Routing::default(),
            tools_override: Some(ToolPackPreset::None),
            memory_override: Some(MemoryBackendChoice::Off),
            observer_override: Some(ObserverChoice::Off),
            mode_override: None,
            goal_override: None,
            goal_budget: GoalLaunchBudget::default(),
            auto_approve: false,
            approval_mode_override: None,
            explicit_store_modules: Vec::new(),
            oms_agent_dir: None,
            context_home_dir: None,
            mesh: MeshOptions::default(),
        }
    }

    #[tokio::test]
    async fn live_rpc_server_serves_session_lifecycle_notes_todos_and_config_over_json_lines() {
        let dir = std::env::temp_dir().join(format!("oms-rpc-live-{}", std::process::id()));
        let host = Arc::new(LiveRpcHost::new(
            OmsNextConfig::default(),
            None,
            launch_opts(&dir),
        ));
        let server = RpcServer::new(Arc::clone(&host));

        let (client_in, server_in) = duplex(16 * 1024);
        let (server_out, client_out) = duplex(16 * 1024);
        let serve_task = tokio::spawn(async move {
            server
                .serve(BufReader::new(server_in), server_out)
                .await
                .unwrap();
        });

        let requests = [
            RpcRequest::new(req_id(1), "rpc.hello", json!({"client_name": "test"})),
            RpcRequest::with_typed_params(
                req_id(2),
                "session.new",
                &SessionNewParams {
                    parent_session_id: None,
                    model: None,
                    label: Some("demo".to_owned()),
                },
            )
            .unwrap(),
            RpcRequest::with_typed_params(req_id(3), "session.info", &SessionInfoParams::default())
                .unwrap(),
            RpcRequest::with_typed_params(
                req_id(4),
                "session.label",
                &SessionLabelParams {
                    session_id: None,
                    entry_id: None,
                    label: Some("renamed".to_owned()),
                },
            )
            .unwrap(),
            RpcRequest::with_typed_params(
                req_id(5),
                "session.pin",
                &SessionPinParams {
                    session_id: None,
                    pinned: true,
                },
            )
            .unwrap(),
            RpcRequest::with_typed_params(
                req_id(6),
                "notes.add",
                &NotesAddParams {
                    session_id: None,
                    id: oms_contracts::SessionNoteId::new("n1").unwrap(),
                    body: "keep invariant intact".to_owned(),
                    pinned: true,
                },
            )
            .unwrap(),
            RpcRequest::with_typed_params(req_id(7), "notes.list", &NotesListParams::default())
                .unwrap(),
            RpcRequest::with_typed_params(
                req_id(8),
                "notes.clear",
                &NotesClearParams {
                    session_id: None,
                    include_pinned: false,
                },
            )
            .unwrap(),
            RpcRequest::with_typed_params(
                req_id(9),
                "notes.remove",
                &NotesRemoveParams {
                    session_id: None,
                    id: oms_contracts::SessionNoteId::new("n1").unwrap(),
                },
            )
            .unwrap(),
            RpcRequest::with_typed_params(
                req_id(10),
                "todo.set",
                &TodoSetParams {
                    session_id: None,
                    items: vec![RpcTodoItem {
                        id: TodoItemId::new("t1").unwrap(),
                        title: "Verify RPC".to_owned(),
                        status: RpcTodoStatus::Pending,
                        details: None,
                    }],
                },
            )
            .unwrap(),
            RpcRequest::with_typed_params(
                req_id(11),
                "todo.update",
                &TodoUpdateParams {
                    session_id: None,
                    id: TodoItemId::new("t1").unwrap(),
                    status: RpcTodoStatus::Completed,
                    title: None,
                },
            )
            .unwrap(),
            RpcRequest::with_typed_params(req_id(12), "todo.list", &TodoListParams::default())
                .unwrap(),
            RpcRequest::with_typed_params(req_id(13), "todo.clear", &TodoClearParams::default())
                .unwrap(),
            RpcRequest::with_typed_params(
                req_id(14),
                "config.get",
                &ConfigGetParams {
                    key: Some("mode".to_owned()),
                },
            )
            .unwrap(),
            RpcRequest::with_typed_params(
                req_id(15),
                "mode.set",
                &ModeSetParams {
                    session_id: None,
                    mode: RpcExecutionMode::Plan,
                },
            )
            .unwrap(),
            RpcRequest::with_typed_params(
                req_id(16),
                "session.list",
                &SessionListParams {
                    limit: Some(10),
                    pinned_only: false,
                },
            )
            .unwrap(),
            RpcRequest::with_typed_params(
                req_id(17),
                "session.delete",
                &SessionDeleteParams {
                    session_id: SessionId::new(1),
                },
            )
            .unwrap(),
        ];

        let mut writer = client_in;
        let mut reader = BufReader::new(client_out).lines();
        for req in &requests {
            let line = format!(
                "{}\n",
                serde_json::to_string(&req.clone().into_frame()).unwrap()
            );
            tokio::io::AsyncWriteExt::write_all(&mut writer, line.as_bytes())
                .await
                .unwrap();
            let resp_line = reader.next_line().await.unwrap().unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&resp_line).unwrap();
            assert_eq!(
                parsed["ok"], true,
                "failed request {}: {parsed}",
                req.method
            );
        }

        // Branching an empty or deleted session returns a structured RPC error rather than crashing.
        let empty_branch = RpcRequest::with_typed_params(
            req_id(18),
            "session.branch",
            &SessionBranchParams::default(),
        )
        .unwrap();
        let line = format!(
            "{}\n",
            serde_json::to_string(&empty_branch.into_frame()).unwrap()
        );
        tokio::io::AsyncWriteExt::write_all(&mut writer, line.as_bytes())
            .await
            .unwrap();
        let resp_line = reader.next_line().await.unwrap().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp_line).unwrap();
        assert_eq!(parsed["ok"], false, "expected structured error: {parsed}");

        drop(writer);
        serve_task.await.unwrap();
        host.shutdown_all().await;
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rpc_cancel_slot_guard_clears_streaming_state_on_drop() {
        let meta = Arc::new(RpcSessionMeta {
            session_id: SessionId::new(1),
            branch_id: AtomicU64::new(1),
            lease_epoch: AtomicU64::new(1),
            cancel_slot: StdMutex::new(None),
            steering: StdMutex::new(VecDeque::new()),
            follow_ups: StdMutex::new(VecDeque::new()),
            last_run_id: AtomicU64::new(0),
            last_turn_id: AtomicU64::new(0),
            retry_attempts: AtomicU32::new(0),
            mode: StdMutex::new(RpcExecutionMode::Default),
            model: StdMutex::new("test-model".to_owned()),
            effort: StdMutex::new(EffortPolicy::Auto),
            active_preset: StdMutex::new(None),
            label: StdMutex::new(None),
            pinned: AtomicBool::new(false),
            todos: StdMutex::new(Vec::new()),
        });
        assert!(!meta.is_streaming());
        let (tx, _rx) = CancelSignal::channel();
        *meta.cancel_slot.lock().unwrap() = Some(tx);
        let guard = CancelSlotGuard {
            meta: Arc::clone(&meta),
        };
        assert!(meta.is_streaming());
        drop(guard);
        assert!(!meta.is_streaming());
    }
}
