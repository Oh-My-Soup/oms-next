//! Agent Client Protocol (ACP) JSON-RPC 2.0 IDE stdio server frontend for `oms-next`
//! (`#[cfg(feature = "frontend-acp")]`).
//!
//! Serves newline-delimited JSON-RPC 2.0 frames strictly over stdin/stdout (never writing
//! logs or diagnostics to stdout), managing live durable [`ActiveRuntimeStack`] sessions
//! with canonical session-key tracking, lock-free metadata queries (`load_session` / `cancel`),
//! Verus-verified `oms_kernel::SteeringQueue` ownership with FIFO restoration,
//! true SQLite WAL `fork_session`, cooperative `CancelSignal` cancellation, run-scoped
//! redacted `session/update` event streaming, and graceful observer + confined tool teardown.

#![forbid(unsafe_code)]

mod event_scrub;
mod steering;
mod turn;

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use oms_contracts::{BranchId, EngineEvent, SessionId};
use oms_frontend_acp::{
    AcpError, AcpServer, AcpSessionBackend, CancelParams, CancelResult, ForkSessionParams,
    ForkSessionResult, LoadSessionParams, LoadSessionResult, NewSessionParams, NewSessionResult,
    PromptParams, PromptResult, SteeringParams, SteeringResult, canonical_session_key,
};
use oms_runtime::{
    ActiveRunHandle, AutoApproveTrustedChannel, DEFAULT_EVENT_CHANNEL_CAPACITY,
    DenyAllApprovalChannel,
};
use oms_sdk::{SdkError, SessionStore, TrustedApprovalChannel};
use oms_storage_sqlite::SqliteSessionStore;
use tokio::{
    sync::{Mutex, broadcast, mpsc, watch},
    task::JoinSet,
};

use self::{steering::AcpSteeringState, turn::run_prompt};
use crate::{
    config::{OmsNextConfig, OmsResult},
    ops::print_notices,
    providers::{ProviderKind, parse_model_target_for_provider},
    runtime_stack::{
        ActiveRuntimeStack, RuntimeLaunchOptions, SESSION_SAVE_LIMIT, allocate_next_session_id,
        build_runtime_stack, scrub_with_redactor,
    },
    termination::interrupted,
};

/// Longest wait for the cancelled turn of a session to end.
const TURN_END_LIMIT: Duration = Duration::from_secs(2);
/// Longest wait for the tools of a session to stop after a signal.
const TOOLS_END_LIMIT: Duration = Duration::from_secs(1);

/// Lock-free / non-blocking session metadata stored OUTSIDE the `ActiveRuntimeStack` execution
/// mutex (`H19`, `H20`, `H23`, `H24`) so `load_session`, `steer`, and `cancel` never block behind
/// an active `prompt` turn.
struct AcpSessionMeta {
    session_id: String,
    numeric_id: u64,
    branch_id: AtomicU64,
    lease_epoch: AtomicU64,
    cwd: PathBuf,
    model: String,
    active_run_tracker: Arc<StdMutex<Option<ActiveRunHandle>>>,
    cancel_slot: StdMutex<Option<watch::Sender<bool>>>,
    steering: StdMutex<AcpSteeringState>,
    cancelled_runs: StdMutex<Vec<(u64, u64, Option<String>)>>,
    last_run_id: AtomicU64,
    last_turn_id: AtomicU64,
    /// Another writer took over the session, for example `memory forget`. No prompt can succeed
    /// until `session/load` recovers it.
    is_stale: AtomicBool,
}

struct LiveAcpSession {
    meta: Arc<AcpSessionMeta>,
    parent_session_id: Option<String>,
    stack: Mutex<ActiveRuntimeStack>,
    event_tx: broadcast::Sender<EngineEvent>,
    launch_opts: RuntimeLaunchOptions,
}

/// Live [`AcpSessionBackend`] backed by real `oms-next` [`ActiveRuntimeStack`] sessions.
pub struct LiveAcpBackend {
    cfg: OmsNextConfig,
    base_opts: RuntimeLaunchOptions,
    sessions: Mutex<BTreeMap<String, Arc<LiveAcpSession>>>,
    fork_lock: Mutex<()>,
    /// Held while a stale session is replaced, so that two requests do not recover it twice.
    recovery_lock: Mutex<()>,
}

impl LiveAcpBackend {
    /// Construct a new live ACP backend using the loaded `oms-next` profile & launch options.
    pub fn new(cfg: OmsNextConfig, base_opts: RuntimeLaunchOptions) -> Self {
        Self {
            cfg,
            base_opts,
            sessions: Mutex::new(BTreeMap::new()),
            fork_lock: Mutex::new(()),
            recovery_lock: Mutex::new(()),
        }
    }

    async fn lookup_session(&self, raw_id: &str) -> Result<Arc<LiveAcpSession>, AcpError> {
        let canonical = canonical_session_key(raw_id);
        let guard = self.sessions.lock().await;
        if let Some(sess) = guard.get(&canonical) {
            return Ok(Arc::clone(sess));
        }
        if let Some(sess) = guard.get(raw_id) {
            return Ok(Arc::clone(sess));
        }
        Err(AcpError::SessionNotFound(raw_id.to_owned()))
    }

    /// The live session, if another writer took it over.
    async fn stale_session(&self, key: &str) -> Option<Arc<LiveAcpSession>> {
        self.lookup_session(key)
            .await
            .ok()
            .filter(|session| session.meta.is_stale.load(Ordering::Acquire))
    }

    /// Inspect recorded cancelled `(run_id, reason)` entries for a live session (diagnostics/testing).
    pub async fn cancelled_runs(&self, session_id: &str) -> Vec<(u64, Option<String>)> {
        let Ok(session) = self.lookup_session(session_id).await else {
            return Vec::new();
        };
        let log = session
            .meta
            .cancelled_runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        log.iter()
            .map(|(rid, _tid, reason)| (*rid, reason.clone()))
            .collect()
    }

    /// Inspect recorded cancelled `(run_id, turn_id, reason)` tuples for a live session (`H19`).
    pub async fn cancelled_run_turns(&self, session_id: &str) -> Vec<(u64, u64, Option<String>)> {
        let Ok(session) = self.lookup_session(session_id).await else {
            return Vec::new();
        };
        let cancelled = session
            .meta
            .cancelled_runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        cancelled
    }

    /// Inspect the active workspace/model metadata for a live session without locking its stack.
    pub async fn session_workspace_and_model(&self, session_id: &str) -> Option<(PathBuf, String)> {
        let session = self.lookup_session(session_id).await.ok()?;
        Some((session.meta.cwd.clone(), session.meta.model.clone()))
    }

    /// Cancel any in-flight turns cooperatively and cleanly tear down every session's observer
    /// and confined tool hosts on EOF (`H26`, `L5`).
    pub async fn shutdown_all(&self) {
        let drained: Vec<Arc<LiveAcpSession>> = {
            let mut guard = self.sessions.lock().await;
            std::mem::take(&mut *guard).into_values().collect()
        };

        // Every turn gets its signal at once, so none waits for another session to close.
        for session in &drained {
            let slot = session
                .meta
                .cancel_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(tx) = slot.as_ref() {
                tx.send_replace(true);
            }
        }
        let mut closing: JoinSet<()> = drained.into_iter().map(close_session).collect();
        // A panic in one session must not keep the others from being closed.
        while closing.join_next().await.is_some() {}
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
        print_notices(&stack.skipped_notices);

        let numeric_id = stack.session_id.as_u64();
        let canonical_id = canonical_session_key(&format!("sess-{numeric_id}"));
        let branch_id = stack.branch_id.as_u64();
        let lease_epoch = stack.coordinator.writer_lease_epoch().as_u64();
        let active_run_tracker = stack.coordinator.active_run_tracker();
        let cwd = stack.workspace.clone();
        let model = stack.provider_spec.display_name.clone();

        let meta = Arc::new(AcpSessionMeta {
            session_id: canonical_id,
            numeric_id,
            branch_id: AtomicU64::new(branch_id),
            lease_epoch: AtomicU64::new(lease_epoch),
            cwd,
            model,
            active_run_tracker,
            cancel_slot: StdMutex::new(None),
            steering: StdMutex::new(AcpSteeringState::new()),
            cancelled_runs: StdMutex::new(Vec::new()),
            last_run_id: AtomicU64::new(0),
            last_turn_id: AtomicU64::new(0),
            is_stale: AtomicBool::new(false),
        });

        Ok(Arc::new(LiveAcpSession {
            meta,
            parent_session_id,
            stack: Mutex::new(stack),
            event_tx,
            launch_opts,
        }))
    }
}

#[async_trait]
impl AcpSessionBackend for LiveAcpBackend {
    async fn new_session(&self, params: NewSessionParams) -> Result<NewSessionResult, AcpError> {
        let mut launch_opts = self.base_opts.clone();
        launch_opts.session_id = None;
        launch_opts.branch_id = None;
        launch_opts.require_existing_session = false;

        if let Some(cwd) = params
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            launch_opts.workspace = PathBuf::from(cwd);
        }

        if let Some(model) = params
            .model
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let explicit_provider = launch_opts
                .provider_override
                .as_deref()
                .and_then(ProviderKind::parse);
            let (kind, model_id, effort) =
                parse_model_target_for_provider(model, explicit_provider);
            if let Some(provider) = kind {
                launch_opts.provider_override = Some(provider.as_str().to_owned());
            }
            if model_id.is_empty() {
                launch_opts.model_override = Some(model.to_owned());
            } else {
                launch_opts.model_override = Some(model_id);
            }
            if let Some(eff) = effort {
                launch_opts.thinking_effort_override = Some(eff);
            }
        }

        let session = self.build_live_session(launch_opts, None).await?;
        let key = session.meta.session_id.clone();
        let branch_id = session.meta.branch_id.load(Ordering::Acquire);
        let lease_epoch = session.meta.lease_epoch.load(Ordering::Acquire);

        self.sessions.lock().await.insert(key.clone(), session);

        Ok(NewSessionResult {
            session_id: key,
            branch_id,
            lease_epoch,
        })
    }

    async fn load_session(&self, params: LoadSessionParams) -> Result<LoadSessionResult, AcpError> {
        let numeric_id = parse_numeric_session_id(&params.session_id)?;
        if matches!(params.branch_id, Some(0)) {
            return Err(AcpError::InvalidParams(
                "branch_id must be a positive integer".to_owned(),
            ));
        }
        let canonical = canonical_session_key(&params.session_id);

        let mut stale = self.stale_session(&canonical).await;
        let mut _recovery = None;
        if stale.is_some() {
            _recovery = Some(self.recovery_lock.lock().await);
            // Another request may have recovered it in the meantime.
            stale = self.stale_session(&canonical).await;
        }

        // `H23` & `H24`: Answer metadata queries immediately from lock-free `AcpSessionMeta`
        // without waiting on an active `prompt` holding `session.stack`.
        let live = match &stale {
            Some(_) => None,
            None => self.lookup_session(&canonical).await.ok(),
        };
        if let Some(existing) = live {
            let current_branch = existing.meta.branch_id.load(Ordering::Acquire);
            let branch_matches = params
                .branch_id
                .is_none_or(|branch| branch == current_branch);
            if branch_matches {
                return Ok(LoadSessionResult {
                    session_id: existing.meta.session_id.clone(),
                    branch_id: current_branch,
                    lease_epoch: existing.meta.lease_epoch.load(Ordering::Acquire),
                    loaded: true,
                });
            }
        }

        // `H21`: Enforce `require_existing_session = true` and pass requested `branch_id` so
        // missing sessions fail closed with `AcpError::SessionNotFound` instead of creating a new one.
        let mut launch_opts = self.base_opts.clone();
        let mut parent_session_id = None;
        let mut branch_id = params.branch_id;
        if let Some(stale) = &stale {
            // Go on with the model and the workspace that the session had.
            launch_opts = stale.launch_opts.clone();
            parent_session_id.clone_from(&stale.parent_session_id);
            branch_id = branch_id.or_else(|| Some(stale.meta.branch_id.load(Ordering::Acquire)));
        }
        launch_opts.session_id = Some(numeric_id);
        launch_opts.branch_id = branch_id;
        launch_opts.require_existing_session = true;
        if let Some(cwd) = params
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            launch_opts.workspace = PathBuf::from(cwd);
        }

        let session = self
            .build_live_session(launch_opts, parent_session_id)
            .await?;
        let branch_id = session.meta.branch_id.load(Ordering::Acquire);
        let lease_epoch = session.meta.lease_epoch.load(Ordering::Acquire);
        let key = session.meta.session_id.clone();

        self.sessions
            .lock()
            .await
            .insert(key.clone(), Arc::clone(&session));
        // Until here the stale session stayed, so that a failed recovery loses nothing of it.
        if let Some(stale) = stale {
            // Notes that no turn has taken yet.
            let notes = std::mem::replace(
                &mut *stale
                    .meta
                    .steering
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                AcpSteeringState::new(),
            );
            *session
                .meta
                .steering
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = notes;
            close_session(stale).await;
        }

        Ok(LoadSessionResult {
            session_id: key,
            branch_id,
            lease_epoch,
            loaded: true,
        })
    }

    async fn fork_session(&self, params: ForkSessionParams) -> Result<ForkSessionResult, AcpError> {
        if matches!(params.from_branch_id, Some(0)) {
            return Err(AcpError::InvalidParams(
                "from_branch_id must be a positive integer".to_owned(),
            ));
        }

        // Resolve parent session either from active memory or durable SQLite WAL storage.
        let (parent_numeric_id, parent_canonical, default_branch, mut fork_opts) =
            if let Ok(parent) = self.lookup_session(&params.session_id).await {
                (
                    parent.meta.numeric_id,
                    parent.meta.session_id.clone(),
                    BranchId::new(parent.meta.branch_id.load(Ordering::Acquire)),
                    parent.launch_opts.clone(),
                )
            } else {
                let numeric_id = parse_numeric_session_id(&params.session_id)?;
                let canonical = canonical_session_key(&params.session_id);
                let db_path = self.base_opts.data_dir.join("sessions.sqlite");
                if !db_path.is_file() {
                    return Err(AcpError::SessionNotFound(params.session_id));
                }
                let store = SqliteSessionStore::open(&db_path).map_err(|error| {
                    AcpError::Io(format!("failed opening sessions.sqlite: {error}"))
                })?;
                let header = store
                    .load_header(SessionId::new(numeric_id))
                    .await
                    .map_err(|error| {
                        AcpError::Io(format!("failed loading parent session header: {error}"))
                    })?
                    .ok_or_else(|| AcpError::SessionNotFound(params.session_id.clone()))?;
                (
                    numeric_id,
                    canonical,
                    header.active_branch_id,
                    self.base_opts.clone(),
                )
            };

        let from_branch = params.from_branch_id.map_or(default_branch, BranchId::new);

        // `H22`: Execute real durable SQLite WAL `SqliteSessionStore::fork_session` copying
        // parent transcript, scoped blobs, and adopted receipts into a fresh child session.
        let new_sid = {
            let _fork_guard = self.fork_lock.lock().await;
            let store = SqliteSessionStore::open(fork_opts.data_dir.join("sessions.sqlite"))
                .map_err(|error| {
                    AcpError::Io(format!("failed opening sessions.sqlite: {error}"))
                })?;
            let candidate_sid = allocate_next_session_id(&store).map_err(AcpError::Io)?;
            store
                .fork_session(
                    SessionId::new(parent_numeric_id),
                    from_branch,
                    candidate_sid,
                    params.label.as_deref(),
                )
                .map_err(|err| match err {
                    SdkError::NotFound(msg) => {
                        if msg.to_ascii_lowercase().contains("branch") {
                            AcpError::InvalidParams(msg)
                        } else {
                            AcpError::SessionNotFound(parent_canonical.clone())
                        }
                    }
                    other => AcpError::Io(format!("failed forking session: {other}")),
                })?;
            candidate_sid
        };

        fork_opts.session_id = Some(new_sid.as_u64());
        fork_opts.branch_id = Some(BranchId::initial().as_u64());
        fork_opts.require_existing_session = true;

        let forked = self
            .build_live_session(fork_opts, Some(parent_canonical.clone()))
            .await?;
        let branch_id = forked.meta.branch_id.load(Ordering::Acquire);
        let lease_epoch = forked.meta.lease_epoch.load(Ordering::Acquire);
        let child_id = forked.meta.session_id.clone();
        let parent_id = forked.parent_session_id.clone().unwrap_or(parent_canonical);

        self.sessions.lock().await.insert(child_id.clone(), forked);

        Ok(ForkSessionResult {
            session_id: child_id,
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
        run_prompt(&session, &params, &event_tx).await
    }

    async fn steer(&self, params: SteeringParams) -> Result<SteeringResult, AcpError> {
        let session = self.lookup_session(&params.session_id).await?;
        {
            let mut st = session
                .meta
                .steering
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _ = st.enqueue(params.text)?;
        }
        let active_run = *session
            .meta
            .active_run_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let run_id = params
            .run_id
            .or_else(|| active_run.map(|handle| handle.run_id.as_u64()))
            .unwrap_or_else(|| session.meta.last_run_id.load(Ordering::Acquire).max(1));

        Ok(SteeringResult {
            accepted: true,
            session_id: session.meta.session_id.clone(),
            run_id,
        })
    }

    async fn cancel(&self, params: CancelParams) -> Result<CancelResult, AcpError> {
        let session = self.lookup_session(&params.session_id).await?;
        let active_opt = *session
            .meta
            .active_run_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // `H19`: Validate against the coordinator's real active `(run_id, turn_id)`.
        // If no matching active run exists, return `cancelled: false`.
        let matched_active = match active_opt {
            Some(active) => {
                if let Some(requested_rid) = params.run_id {
                    if requested_rid != active.run_id.as_u64() {
                        return Ok(CancelResult {
                            cancelled: false,
                            session_id: session.meta.session_id.clone(),
                        });
                    }
                }
                Some(active)
            }
            None => None,
        };

        let trigger = {
            let slot = session
                .meta
                .cancel_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slot.clone()
        };

        let Some(tx) = trigger else {
            return Ok(CancelResult {
                cancelled: false,
                session_id: session.meta.session_id.clone(),
            });
        };

        // If `params.run_id` was explicitly provided while `active_run_tracker` has not yet
        // published an active run, refuse to cancel blindly.
        if matched_active.is_none() && params.run_id.is_some() {
            return Ok(CancelResult {
                cancelled: false,
                session_id: session.meta.session_id.clone(),
            });
        }

        #[expect(
            clippy::let_underscore_must_use,
            reason = "a closed receiver means the turn already finished"
        )]
        let _ = tx.send(true);
        let (recorded_run, recorded_turn) = match matched_active {
            Some(active) => (active.run_id.as_u64(), active.turn_id.as_u64()),
            None => (
                session.meta.last_run_id.load(Ordering::Acquire),
                session.meta.last_turn_id.load(Ordering::Acquire),
            ),
        };
        session
            .meta
            .cancelled_runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((recorded_run, recorded_turn, params.reason));

        Ok(CancelResult {
            cancelled: true,
            session_id: session.meta.session_id.clone(),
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

    let message = tokio::select! {
        biased;
        message = interrupted() => message,
        serve_res = async {
            let serve_res = server.serve(reader, writer).await;
            backend.shutdown_all().await;
            serve_res
        } => return serve_res.map_err(|error| format!("ACP server error: {error}")),
    };

    // Prompt turns run in their own tasks, so they must be cancelled here.
    #[expect(
        clippy::let_underscore_must_use,
        reason = "the process ends either way, and ending the runtime drops the remaining turns"
    )]
    let _ = tokio::time::timeout(
        TURN_END_LIMIT + SESSION_SAVE_LIMIT + TOOLS_END_LIMIT,
        backend.shutdown_all(),
    )
    .await;
    Err(message)
}

/// Wait for the cancelled turn of `session`, then close the session.
async fn close_session(session: Arc<LiveAcpSession>) {
    if let Ok(mut stack) = tokio::time::timeout(TURN_END_LIMIT, session.stack.lock()).await {
        let report = stack.shutdown_gracefully().await;
        let notices: Vec<String> = report
            .notices()
            .iter()
            .map(|notice| scrub_with_redactor(&stack.redactor, notice))
            .collect();
        print_notices(&notices);
    }
}

fn make_approval_channel(auto_approve: bool) -> Arc<dyn TrustedApprovalChannel> {
    if auto_approve {
        Arc::new(AutoApproveTrustedChannel)
    } else {
        Arc::new(DenyAllApprovalChannel::default())
    }
}

fn parse_numeric_session_id(raw: &str) -> Result<u64, AcpError> {
    let canonical = canonical_session_key(raw);
    let num_str = canonical.strip_prefix("sess-").unwrap_or(&canonical);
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
            return AcpError::SessionNotFound(canonical_session_key(&format!("sess-{sid}")));
        }
    }
    AcpError::Io(err)
}

#[cfg(all(test, feature = "observer-observational", feature = "provider-ollama"))]
#[allow(clippy::unwrap_used, reason = "test code")]
mod tests {
    use std::{fs, net::TcpListener, path::Path, time::Instant};

    use super::*;
    use crate::config::{MemoryBackendChoice, ObserverChoice, ToolPackPreset};

    /// Options for sessions below `dir` whose provider is at `address`.
    fn launch_options(dir: &Path, address: &str) -> RuntimeLaunchOptions {
        let workspace = dir.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        RuntimeLaunchOptions {
            workspace,
            data_dir: dir.join("data"),
            explicit_data_dir: true,
            session_id: None,
            branch_id: None,
            require_existing_session: false,
            provider_override: Some("ollama".to_owned()),
            model_override: Some("test-model".to_owned()),
            endpoint_override: Some(format!("http://{address}")),
            thinking_effort_override: None,
            tools_override: Some(ToolPackPreset::None),
            memory_override: Some(MemoryBackendChoice::Off),
            observer_override: Some(ObserverChoice::Observational),
            mode_override: None,
            goal_override: None,
            auto_approve: false,
            yolo: false,
            explicit_store_modules: Vec::new(),
            oms_agent_dir: None,
        }
    }

    fn hello(session_id: &str) -> PromptParams {
        PromptParams {
            session_id: session_id.to_owned(),
            prompt: Vec::new(),
            text: Some("hello".to_owned()),
        }
    }

    /// `memory forget` takes over the sessions of the project in the same way as a second program
    /// that resumes one.
    #[tokio::test]
    async fn a_session_that_another_writer_took_over_is_recovered_by_loading_it() {
        let dir = std::env::temp_dir().join(format!("oms-next-acp-stale-{}", std::process::id()));
        // Nothing listens on this address, so a prompt that gets as far as the provider fails too.
        let mut opts = launch_options(&dir, "127.0.0.1:1");
        opts.observer_override = Some(ObserverChoice::Off);
        let backend = LiveAcpBackend::new(OmsNextConfig::default(), opts.clone());
        let other_program = LiveAcpBackend::new(OmsNextConfig::default(), opts);
        let session = backend
            .new_session(NewSessionParams {
                cwd: None,
                model: Some("other-model".to_owned()),
                mcp_servers: Vec::new(),
            })
            .await
            .unwrap();
        let load = || LoadSessionParams {
            session_id: session.session_id.clone(),
            branch_id: None,
            cwd: None,
        };
        let taken = other_program.load_session(load()).await.unwrap();
        assert!(taken.lease_epoch > session.lease_epoch);

        let prompt = async || {
            let (event_tx, _events) = mpsc::channel(256);
            let params = hello(&session.session_id);
            backend
                .prompt(params, event_tx)
                .await
                .unwrap_err()
                .to_string()
        };
        let error = prompt().await;
        assert!(error.contains("stale"), "{error}");

        // A recovery that fails loses neither the model nor the notes of the session.
        backend
            .steer(SteeringParams {
                session_id: session.session_id.clone(),
                run_id: None,
                text: "a note".to_owned(),
            })
            .await
            .unwrap();
        let failed = backend
            .load_session(LoadSessionParams {
                // The data directory may not be in the workspace.
                cwd: Some(dir.to_str().unwrap().to_owned()),
                ..load()
            })
            .await;
        assert!(failed.is_err());

        let recovered = backend.load_session(load()).await.unwrap();
        assert!(recovered.lease_epoch > taken.lease_epoch);
        let (_, model) = backend
            .session_workspace_and_model(&session.session_id)
            .await
            .unwrap();
        assert!(model.contains("other-model"), "{model}");
        let live = backend.lookup_session(&session.session_id).await.unwrap();
        let note = live
            .meta
            .steering
            .lock()
            .unwrap()
            .claim_and_submit_next()
            .unwrap();
        assert_eq!(note.map(|(_, text)| text).as_deref(), Some("a note"));
        drop(live);
        let error = prompt().await;
        assert!(!error.contains("stale"), "{error}");

        // Loading a session that works changes nothing.
        let again = backend.load_session(load()).await.unwrap();
        assert_eq!(again.lease_epoch, recovered.lease_epoch);
        backend.shutdown_all().await;
        other_program.shutdown_all().await;
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn all_sessions_close_within_the_limit_of_one() {
        // Connections are taken by the system, and nobody ever answers.
        let silent = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = silent.local_addr().unwrap();
        let dir = std::env::temp_dir().join(format!("oms-next-acp-close-{}", std::process::id()));
        let cfg = OmsNextConfig {
            observer_ws_url: Some(format!("ws://{address}")),
            ..OmsNextConfig::default()
        };
        let opts = launch_options(&dir, &address.to_string());
        let backend = Arc::new(LiveAcpBackend::new(cfg, opts));

        let mut prompts = Vec::new();
        for _ in 0..3 {
            let session = backend
                .new_session(NewSessionParams {
                    cwd: None,
                    model: None,
                    mcp_servers: Vec::new(),
                })
                .await
                .unwrap();
            let (event_tx, mut events) = mpsc::channel(256);
            let backend = Arc::clone(&backend);
            let prompt =
                tokio::spawn(
                    async move { backend.prompt(hello(&session.session_id), event_tx).await },
                );
            // The turn runs once its first event arrives.
            events.recv().await.unwrap();
            prompts.push((prompt, events));
        }

        let started = Instant::now();
        backend.shutdown_all().await;
        let elapsed = started.elapsed();
        assert!(elapsed < TURN_END_LIMIT + SESSION_SAVE_LIMIT, "{elapsed:?}");
        for (prompt, _events) in prompts {
            assert_eq!(prompt.await.unwrap().unwrap().stop_reason, "cancelled");
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
