//! Agent Client Protocol (ACP) JSON-RPC 2.0 IDE stdio server frontend for `oms-next`
//! (`#[cfg(feature = "frontend-acp")]`).
//!
//! Serves newline-delimited JSON-RPC 2.0 frames strictly over stdin/stdout (never writing logs or
//! diagnostics to stdout), managing live durable sessions with canonical session-key tracking,
//! lock-free metadata queries (`load_session` / `cancel`), Verus-verified
//! `oms_kernel::SteeringQueue` ownership with FIFO restoration, true SQLite WAL `fork_session`,
//! cooperative `CancelSignal` cancellation, run-scoped redacted `session/update` event streaming,
//! and graceful observer + confined tool teardown.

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
use oms_runtime::{ActiveRunHandle, AutoApproveTrustedChannel, DenyAllApprovalChannel};
use oms_sdk::{SdkError, SessionStore, TrustedApprovalChannel};
use oms_storage_sqlite::SqliteSessionStore;
use tokio::{
    sync::{Mutex, mpsc, watch},
    task::JoinSet,
};

use self::{steering::AcpSteeringState, turn::run_prompt};
use crate::{
    config::{OmsNextConfig, OmsResult},
    ops::print_notices,
    runtime_stack::{
        ActiveRuntimeStack, Client, MeshKeeper, RuntimeLaunchOptions, SESSION_SAVE_LIMIT,
        StackError, StackRole, allocate_next_session_id, build_runtime_stack, scrub_with_redactor,
    },
    termination::interrupted,
};

/// Longest wait for the cancelled turn of a session to end.
const TURN_END_LIMIT: Duration = Duration::from_secs(2);
/// Longest wait for the tools of a session to stop after a signal.
const TOOLS_END_LIMIT: Duration = Duration::from_secs(1);

/// Lock-free / non-blocking session metadata stored OUTSIDE the `ActiveRuntimeStack` execution
/// mutex so `load_session`, `steer`, and `cancel` never block behind an active `prompt` turn.
struct AcpSessionMeta {
    session_id: String,
    numeric_id: u64,
    branch_id: AtomicU64,
    lease_epoch: AtomicU64,
    active_run_tracker: Arc<StdMutex<Option<ActiveRunHandle>>>,
    cancel_slot: StdMutex<Option<watch::Sender<bool>>>,
    steering: StdMutex<AcpSteeringState>,
    last_run_id: AtomicU64,
    last_turn_id: AtomicU64,
    /// Another writer took over the session, for example `memory forget`. No prompt can succeed
    /// until `session/load` recovers it.
    is_stale: AtomicBool,
}

impl AcpSessionMeta {
    fn runs_turn(&self) -> bool {
        self.cancel_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Cancel the running turn. Returns whether there is one.
    fn cancel_turn(&self) -> bool {
        let slot = self
            .cancel_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(turn) = slot.as_ref() {
            turn.send_replace(true);
        }
        slot.is_some()
    }
}

struct LiveAcpSession {
    meta: Arc<AcpSessionMeta>,
    parent_session_id: Option<String>,
    stack: Mutex<Option<ActiveRuntimeStack>>,
    launch_opts: RuntimeLaunchOptions,
}

/// Live [`AcpSessionBackend`] backed by real `oms-next` [`ActiveRuntimeStack`] sessions.
pub(crate) struct LiveAcpBackend {
    cfg: OmsNextConfig,
    /// The file `cfg` was loaded from, or `None` for the default path.
    config_path: Option<PathBuf>,
    base_opts: RuntimeLaunchOptions,
    sessions: Mutex<BTreeMap<String, Arc<LiveAcpSession>>>,
    fork_lock: Mutex<()>,
    /// Held while a session is opened, so that two requests do not both open it.
    load_lock: Mutex<()>,
}

impl LiveAcpBackend {
    /// Construct a new live ACP backend using the loaded `oms-next` profile & launch options.
    fn new(
        cfg: OmsNextConfig,
        config_path: Option<PathBuf>,
        base_opts: RuntimeLaunchOptions,
    ) -> Self {
        Self {
            cfg,
            config_path,
            base_opts,
            sessions: Mutex::new(BTreeMap::new()),
            fork_lock: Mutex::new(()),
            load_lock: Mutex::new(()),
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

    /// The answer to `session/load` if the session is already open on `branch_id`, or on any branch
    /// if it is `None`. Does not wait for a running turn.
    async fn already_loaded(&self, key: &str, branch_id: Option<u64>) -> Option<LoadSessionResult> {
        let session = self.lookup_session(key).await.ok()?;
        let current_branch = session.meta.branch_id.load(Ordering::Acquire);
        if session.meta.is_stale.load(Ordering::Acquire)
            || branch_id.is_some_and(|branch| branch != current_branch)
        {
            return None;
        }
        Some(LoadSessionResult {
            session_id: session.meta.session_id.clone(),
            branch_id: current_branch,
            lease_epoch: session.meta.lease_epoch.load(Ordering::Acquire),
            loaded: true,
        })
    }

    /// Cancel any in-flight turns cooperatively and cleanly tear down every session's observer
    /// and confined tool hosts on EOF.
    async fn shutdown_all(&self) {
        let drained: Vec<Arc<LiveAcpSession>> = {
            let mut guard = self.sessions.lock().await;
            std::mem::take(&mut *guard).into_values().collect()
        };

        // Every turn gets its signal at once, so none waits for another session to close.
        for session in &drained {
            session.meta.cancel_turn();
        }
        let mut closing: JoinSet<()> = drained.into_iter().map(close_session).collect();
        // A panic in one session must not keep the others from being closed.
        while closing.join_next().await.is_some() {}
    }

    async fn build_live_session(
        &self,
        mut launch_opts: RuntimeLaunchOptions,
        parent_session_id: Option<String>,
    ) -> Result<Arc<LiveAcpSession>, AcpError> {
        let approval_channel = make_approval_channel(launch_opts.auto_approve);

        // The client chooses the workspace of each session.
        let mut cfg = self.cfg.clone();
        let mut notices =
            cfg.sanitize_workspace_config(self.config_path.as_deref(), &launch_opts.workspace);
        match cfg.apply_project_config(&launch_opts.workspace) {
            Ok(report) => notices.extend(report.notices()),
            Err(error) => return Err(AcpError::InvalidParams(error)),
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
            StackError::SessionNotFound(_) => AcpError::SessionNotFound(canonical_session_key(
                &launch_opts.session_id.unwrap_or_default().to_string(),
            )),
            StackError::BranchNotFound(message) => AcpError::InvalidParams(message),
            other => AcpError::Io(other.into()),
        })?;
        print_notices(&stack.skipped_notices);
        // `session/load` and `session/fork` go on with these options, on the same model and server.
        launch_opts.routing = stack.routing.clone();

        let numeric_id = stack.session_id.as_u64();
        let canonical_id = canonical_session_key(&format!("sess-{numeric_id}"));
        let branch_id = stack.branch_id.as_u64();
        let lease_epoch = stack.coordinator.writer_lease_epoch().as_u64();
        let active_run_tracker = stack.coordinator.active_run_tracker();

        let meta = Arc::new(AcpSessionMeta {
            session_id: canonical_id,
            numeric_id,
            branch_id: AtomicU64::new(branch_id),
            lease_epoch: AtomicU64::new(lease_epoch),
            active_run_tracker,
            cancel_slot: StdMutex::new(None),
            steering: StdMutex::new(AcpSteeringState::new()),
            last_run_id: AtomicU64::new(0),
            last_turn_id: AtomicU64::new(0),
            is_stale: AtomicBool::new(false),
        });

        Ok(Arc::new(LiveAcpSession {
            meta,
            parent_session_id,
            stack: Mutex::new(Some(stack)),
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
            // It can have a provider in front and an effort at the end, as with `--model`.
            launch_opts.model_override = Some(model.to_owned());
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

        if let Some(loaded) = self.already_loaded(&canonical, params.branch_id).await {
            return Ok(loaded);
        }
        let loading = self.load_lock.lock().await;
        // Another request may have opened it in the meantime.
        if let Some(loaded) = self.already_loaded(&canonical, params.branch_id).await {
            return Ok(loaded);
        }

        // The session is still open here if another writer took it over, or if the request names
        // another branch.
        let replaced = self.lookup_session(&canonical).await.ok();
        let mut launch_opts = self.base_opts.clone();
        let mut parent_session_id = None;
        let mut branch_id = params.branch_id;
        if let Some(replaced) = &replaced {
            // Go on with the model and the workspace that the session had.
            launch_opts = replaced.launch_opts.clone();
            parent_session_id.clone_from(&replaced.parent_session_id);
            branch_id = branch_id.or_else(|| Some(replaced.meta.branch_id.load(Ordering::Acquire)));
        }
        launch_opts.session_id = Some(numeric_id);
        launch_opts.branch_id = branch_id;
        // A session that does not exist is an error here, and must not be created.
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

        // The waiting notes come along at once, so that a prompt gets them in their order and does
        // not run without them.
        let moved = {
            let mut sessions = self.sessions.lock().await;
            sessions.insert(key.clone(), Arc::clone(&session));
            replaced
                .as_ref()
                .map_or(Ok(()), |old| move_waiting_notes(&old.meta, &session.meta))
        };
        drop(loading);
        // Until here the replaced session stayed, so that a failed load loses nothing of it.
        if let Some(replaced) = replaced {
            // The new session holds the lease, so a turn of the old one can save nothing more.
            replaced.meta.cancel_turn();
            let old = Arc::clone(&replaced.meta);
            close_session(replaced).await;
            moved?;
            // The cancelled turn has now returned its note, unless the session already has it.
            move_waiting_notes(&old, &session.meta)?;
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
        let (parent_numeric_id, parent_canonical, default_branch, mut fork_opts, live) =
            if let Ok(parent) = self.lookup_session(&params.session_id).await {
                (
                    parent.meta.numeric_id,
                    parent.meta.session_id.clone(),
                    BranchId::new(parent.meta.branch_id.load(Ordering::Acquire)),
                    parent.launch_opts.clone(),
                    Some(Arc::clone(&parent.meta)),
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
                    None,
                )
            };

        let from_branch = params.from_branch_id.map_or(default_branch, BranchId::new);

        // Execute real durable SQLite WAL `SqliteSessionStore::fork_session` copying
        // parent transcript, scoped blobs, and adopted receipts into a fresh child session.
        let new_sid = {
            let _fork_guard = self.fork_lock.lock().await;
            let store = SqliteSessionStore::open(fork_opts.data_dir.join("sessions.sqlite"))
                .map_err(|error| {
                    AcpError::Io(format!("failed opening sessions.sqlite: {error}"))
                })?;
            let candidate_sid = allocate_next_session_id(&store).map_err(AcpError::Io)?;
            // Open work on the branch of a running turn belongs to that turn, which ends it.
            // Elsewhere it is from a crash or a turn that failed.
            let runs_turn = live.is_some_and(|parent| parent.runs_turn());
            let fork = if runs_turn && from_branch == default_branch {
                SqliteSessionStore::fork_session_during_turn
            } else {
                SqliteSessionStore::fork_session
            };
            fork(
                &store,
                SessionId::new(parent_numeric_id),
                from_branch,
                candidate_sid,
                params.label.as_deref(),
            )
            .map_err(|err| match err {
                SdkError::InvalidArgument(msg) => AcpError::InvalidParams(msg),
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
            st.enqueue(params.text)?;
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
        let active_run = *session
            .meta
            .active_run_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // A request for one run must not cancel another. The run gets its ID a moment after the
        // turn can be cancelled, and such a request is refused until then.
        let is_other_run = params
            .run_id
            .is_some_and(|requested| active_run.is_none_or(|run| run.run_id.as_u64() != requested));
        Ok(CancelResult {
            cancelled: !is_other_run && session.meta.cancel_turn(),
            session_id: session.meta.session_id.clone(),
        })
    }
}

/// Run the ACP JSON-RPC 2.0 IDE server over `tokio::io::stdin()` / `tokio::io::stdout()`.
///
/// Stdout is exclusively dedicated to newline-delimited JSON-RPC 2.0 frames.
///
/// `config_path` is the file `cfg` was loaded from, or `None` for the default path.
pub async fn run_acp_stdio_server(
    cfg: OmsNextConfig,
    config_path: Option<PathBuf>,
    opts: RuntimeLaunchOptions,
) -> OmsResult<()> {
    let backend = Arc::new(LiveAcpBackend::new(cfg, config_path, opts));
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

/// Move the notes that no turn of `old` holds behind those of `new`.
fn move_waiting_notes(old: &AcpSessionMeta, new: &AcpSessionMeta) -> Result<(), AcpError> {
    let mut old_notes = old
        .steering
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut new_notes = new
        .steering
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    old_notes.move_waiting_to(&mut new_notes)
}

/// Wait for the cancelled turn of `session`, then close the session and wait for its background
/// storage tasks to release their SQLite handles.
async fn close_session(session: Arc<LiveAcpSession>) {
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
    // `parse` alone also accepts a sign. `+1` would then open session 1 under a second key.
    let is_number = num_str.bytes().all(|byte| byte.is_ascii_digit());
    let parsed = num_str
        .parse::<u64>()
        .ok()
        .filter(|_| is_number)
        .ok_or_else(|| {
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

#[cfg(all(feature = "observer-observational", feature = "provider-ollama"))]
#[cfg(test)]
mod tests {
    use std::{fs, net::TcpListener, path::Path, time::Instant};

    use tokio::{task::JoinHandle, time::timeout};

    use super::*;
    use crate::{
        config::{MemoryBackendChoice, ObserverChoice, ToolPackPreset},
        mesh_options::MeshOptions,
        providers::Routing,
    };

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
            routing: Routing::default(),
            tools_override: Some(ToolPackPreset::None),
            memory_override: Some(MemoryBackendChoice::Off),
            observer_override: Some(ObserverChoice::Observational),
            mode_override: None,
            goal_override: None,
            auto_approve: false,
            approval_mode_override: None,
            explicit_store_modules: Vec::new(),
            oms_agent_dir: None,
            mesh: MeshOptions::default(),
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
        let backend = LiveAcpBackend::new(OmsNextConfig::default(), None, opts.clone());
        let other_program = LiveAcpBackend::new(OmsNextConfig::default(), None, opts);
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
        let live = backend.lookup_session(&session.session_id).await.unwrap();
        let model = live
            .stack
            .lock()
            .await
            .as_ref()
            .unwrap()
            .provider_spec
            .model_id
            .clone();
        assert_eq!(model, "other-model");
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

    /// A provider that takes connections and never answers, and a backend with a new session.
    async fn silent_session(name: &str) -> (PathBuf, TcpListener, Arc<LiveAcpBackend>, String) {
        let silent = TcpListener::bind("127.0.0.1:0").unwrap();
        let dir = std::env::temp_dir().join(format!("oms-next-acp-{name}-{}", std::process::id()));
        let mut opts = launch_options(&dir, &silent.local_addr().unwrap().to_string());
        opts.observer_override = Some(ObserverChoice::Off);
        let backend = Arc::new(LiveAcpBackend::new(OmsNextConfig::default(), None, opts));
        let session = backend.new_session(NewSessionParams::default()).await;
        (dir, silent, backend, session.unwrap().session_id)
    }

    /// Start a turn, and return it with its events once it runs.
    async fn running_turn(
        backend: &Arc<LiveAcpBackend>,
        session_id: &str,
    ) -> (
        JoinHandle<Result<PromptResult, AcpError>>,
        mpsc::Receiver<EngineEvent>,
    ) {
        let (event_tx, mut events) = mpsc::channel(256);
        let (backend, params) = (Arc::clone(backend), hello(session_id));
        let turn = tokio::spawn(async move { backend.prompt(params, event_tx).await });
        events.recv().await.unwrap();
        (turn, events)
    }

    fn load_params(session_id: &str) -> LoadSessionParams {
        LoadSessionParams {
            session_id: session_id.to_owned(),
            branch_id: None,
            cwd: None,
        }
    }

    #[tokio::test]
    async fn a_turn_is_cancelled_when_its_client_is_gone() {
        let (dir, _silent, backend, session_id) = silent_session("gone").await;
        let (turn, events) = running_turn(&backend, &session_id).await;
        drop(events);
        let ended = timeout(Duration::from_secs(20), turn).await.unwrap();
        assert_eq!(ended.unwrap().unwrap().stop_reason, "cancelled");
        backend.shutdown_all().await;
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The request to the provider has no outcome yet, but its turn will record one.
    #[tokio::test]
    async fn a_session_is_forked_while_its_turn_runs() {
        let (dir, silent, backend, session_id) = silent_session("fork").await;
        let (turn, events) = running_turn(&backend, &session_id).await;
        let request = tokio::task::spawn_blocking(move || silent.accept());
        let _connection = request.await.unwrap().unwrap();
        let fork = backend
            .fork_session(ForkSessionParams {
                session_id: session_id.clone(),
                from_branch_id: None,
                label: None,
            })
            .await
            .unwrap();
        assert_eq!(fork.parent_session_id, session_id);

        drop(events);
        let ended = timeout(Duration::from_secs(20), turn).await.unwrap();
        assert_eq!(ended.unwrap().unwrap().stop_reason, "cancelled");
        backend.shutdown_all().await;
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A dropped turn records nothing, like one whose last write has failed.
    #[tokio::test]
    async fn a_session_with_the_open_work_of_an_ended_turn_is_not_forked() {
        let (dir, silent, backend, session_id) = silent_session("fork-open").await;
        let (turn, _events) = running_turn(&backend, &session_id).await;
        let request = tokio::task::spawn_blocking(move || silent.accept());
        let _connection = request.await.unwrap().unwrap();
        turn.abort();
        assert!(turn.await.unwrap_err().is_cancelled());
        let fork = backend
            .fork_session(ForkSessionParams {
                session_id,
                from_branch_id: None,
                label: None,
            })
            .await;
        assert!(matches!(fork, Err(AcpError::InvalidParams(_))), "{fork:?}");
        backend.shutdown_all().await;
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_replaced_session_does_not_go_on_with_its_turn() {
        let (dir, _silent, backend, session_id) = silent_session("replaced").await;
        let steer = async |text: &str| {
            let params = SteeringParams {
                session_id: session_id.clone(),
                run_id: None,
                text: text.to_owned(),
            };
            backend.steer(params).await.unwrap();
        };
        steer("taken by the turn").await;
        let (turn, _events) = running_turn(&backend, &session_id).await;
        steer("for the next turn").await;
        let old = backend.lookup_session(&session_id).await.unwrap();
        old.meta.is_stale.store(true, Ordering::Release);
        drop(old);
        backend
            .load_session(load_params(&session_id))
            .await
            .unwrap();
        // The result says how the turn ended, which does not matter here.
        let ended = timeout(Duration::from_secs(20), turn).await.unwrap();
        assert!(ended.is_ok());

        // The note of the old turn must not block the notes of the new session.
        let (turn, events) = running_turn(&backend, &session_id).await;
        drop(events);
        let ended = timeout(Duration::from_secs(20), turn).await.unwrap();
        assert_eq!(ended.unwrap().unwrap().stop_reason, "cancelled");
        backend.shutdown_all().await;
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn loads_of_one_session_at_once_open_it_once() {
        let (dir, _silent, backend, session_id) = silent_session("loads").await;
        backend.shutdown_all().await;
        let load = || backend.load_session(load_params(&session_id));
        let (first, second) = tokio::join!(load(), load());
        assert_eq!(first.unwrap().lease_epoch, second.unwrap().lease_epoch);
        backend.shutdown_all().await;
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_waits_for_recovered_session_background_storage_to_release_handles() {
        use tokio::sync::broadcast;

        for (label, memory_choice) in [
            ("off", MemoryBackendChoice::Off),
            ("local", MemoryBackendChoice::Local),
        ] {
            let dir = std::env::temp_dir().join(format!(
                "oms-next-acp-bg-storage-{label}-{}",
                std::process::id()
            ));
            fs::remove_dir_all(&dir).ok();
            let mut opts = launch_options(&dir, "127.0.0.1:1");
            opts.observer_override = Some(ObserverChoice::Off);
            opts.memory_override = Some(memory_choice);
            let backend = LiveAcpBackend::new(OmsNextConfig::default(), None, opts);

            let session_id = backend
                .new_session(NewSessionParams::default())
                .await
                .unwrap()
                .session_id;
            backend.shutdown_all().await;

            // Recovering a session spawns a background blocking `collect_session_blobs` task (and
            // a retention worker when memory is enabled) holding cloned SQLite handles alongside
            // the coordinator's event sender.
            for attempt in 0..8 {
                backend
                    .load_session(load_params(&session_id))
                    .await
                    .unwrap();
                let mut events = {
                    let live = backend.lookup_session(&session_id).await.unwrap();
                    let guard = live.stack.lock().await;
                    guard.as_ref().unwrap().coordinator.subscribe_events()
                };
                backend.shutdown_all().await;

                let closed = loop {
                    match events.try_recv() {
                        Ok(_) | Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                        Err(broadcast::error::TryRecvError::Closed) => break true,
                        Err(broadcast::error::TryRecvError::Empty) => break false,
                    }
                };
                assert!(
                    closed,
                    "background storage task still holds coordinator handles after shutdown ({label}, attempt {attempt})"
                );
            }

            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sessions_that_start_at_once_get_different_ids() {
        let (dir, _silent, backend, session_id) = silent_session("ids").await;
        let mut starting = JoinSet::new();
        for _ in 0..4 {
            let backend = Arc::clone(&backend);
            starting.spawn(async move { backend.new_session(NewSessionParams::default()).await });
        }
        let mut ids = std::collections::BTreeSet::from([session_id]);
        while let Some(started) = starting.join_next().await {
            ids.insert(started.unwrap().unwrap().session_id);
        }
        assert_eq!(ids.len(), 5, "{ids:?}");
        backend.shutdown_all().await;
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The key and the server of `OpenAI` are not those of a provider in the catalog.
    #[cfg(feature = "provider-openai")]
    #[tokio::test]
    async fn a_model_of_the_client_stays_in_the_chosen_catalog() {
        let dir = std::env::temp_dir().join(format!("oms-next-acp-catalog-{}", std::process::id()));
        let mut opts = launch_options(&dir, "127.0.0.1:1");
        opts.provider_override = Some("oms-catalog".to_owned());
        opts.observer_override = Some(ObserverChoice::Off);
        opts.oms_agent_dir = Some(dir.clone());
        fs::write(
            dir.join("models.yml"),
            "providers:\n  own:\n    baseUrl: http://127.0.0.1:1/v1\n    apiKey: \"sk-own-0123456789\"\n    models:\n      - id: first\n      - id: second\n",
        )
        .unwrap();
        let backend = LiveAcpBackend::new(OmsNextConfig::default(), None, opts);
        let session = backend
            .new_session(NewSessionParams {
                model: Some("second:high".to_owned()),
                ..NewSessionParams::default()
            })
            .await
            .unwrap();
        let live = backend.lookup_session(&session.session_id).await.unwrap();
        let spec = live
            .stack
            .lock()
            .await
            .as_ref()
            .unwrap()
            .provider_spec
            .clone();
        assert!(spec.from_oms_catalog);
        assert_eq!(
            (spec.model_id.as_str(), spec.thinking_effort.as_str()),
            ("second", "high")
        );
        drop(live);
        backend.shutdown_all().await;
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Ollama is in this build and needs no key, so it would take over.
    #[cfg(feature = "provider-openai")]
    #[tokio::test]
    async fn a_loaded_or_forked_session_does_not_move_to_another_provider() {
        let dir = std::env::temp_dir().join(format!("oms-next-acp-pinned-{}", std::process::id()));
        let mut opts = launch_options(&dir, "127.0.0.1:1");
        opts.provider_override = None;
        opts.model_override = None;
        opts.endpoint_override = None;
        opts.observer_override = Some(ObserverChoice::Off);
        opts.oms_agent_dir = Some(dir.clone());
        let models = dir.join("models.yml");
        let own = "  own:\n    baseUrl: http://127.0.0.1:1/v1\n    apiKey: \"sk-own-0123456789\"\n    models:\n      - id: one\n";
        fs::write(&models, format!("providers:\n{own}")).unwrap();
        let backend = LiveAcpBackend::new(OmsNextConfig::default(), None, opts);
        let session = backend.new_session(NewSessionParams::default()).await;
        let session_id = session.unwrap().session_id;
        let fork = || ForkSessionParams {
            session_id: session_id.clone(),
            from_branch_id: None,
            label: None,
        };

        // Another provider is the first one now.
        let new = own.replace("own", "new");
        fs::write(&models, format!("providers:\n{new}{own}")).unwrap();
        let forked = backend.fork_session(fork()).await.unwrap();
        let live = backend.lookup_session(&forked.session_id).await.unwrap();
        let provider = live
            .stack
            .lock()
            .await
            .as_ref()
            .unwrap()
            .provider_spec
            .provider_id
            .clone();
        assert_eq!(provider, "own");
        drop(live);

        fs::remove_file(&models).unwrap();
        let live = backend.lookup_session(&session_id).await.unwrap();
        live.meta.is_stale.store(true, Ordering::Release);
        drop(live);
        let loaded = backend.load_session(load_params(&session_id)).await;
        let forked = backend.fork_session(fork()).await;
        for error in [loaded.unwrap_err(), forked.unwrap_err()] {
            let error = error.to_string();
            assert!(error.contains("`own/one`"), "{error}");
        }
        backend.shutdown_all().await;
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn waiting_notes_are_in_the_new_session_before_the_old_one_has_closed() {
        let (dir, _silent, backend, session_id) = silent_session("notes").await;
        let params = SteeringParams {
            session_id: session_id.clone(),
            run_id: None,
            text: "a note".to_owned(),
        };
        backend.steer(params).await.unwrap();
        let old = backend.lookup_session(&session_id).await.unwrap();
        old.meta.is_stale.store(true, Ordering::Release);

        // The old session cannot close as long as something uses its runtime.
        let in_use = old.stack.lock().await;
        let loading = tokio::spawn({
            let (backend, params) = (Arc::clone(&backend), load_params(&session_id));
            async move { backend.load_session(params).await }
        });
        let new = timeout(Duration::from_secs(20), async {
            loop {
                let session = backend.lookup_session(&session_id).await.unwrap();
                if !Arc::ptr_eq(&session, &old) {
                    return session;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let note = new.meta.steering.lock().unwrap().claim_and_submit_next();
        let text = note.unwrap().map(|(_, text)| text);
        assert_eq!(text.as_deref(), Some("a note"));
        assert!(!loading.is_finished());

        drop(in_use);
        drop(old);
        loading.await.unwrap().unwrap();
        drop(new);
        backend.shutdown_all().await;
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_session_id_has_no_sign() {
        for raw in ["7", " sess-7 ", "session:7", "session-07"] {
            assert_eq!(parse_numeric_session_id(raw).unwrap(), 7, "{raw}");
        }
        for raw in ["+7", "sess-+7", "session:+7", "-7", "0", "sess-", ""] {
            let error = parse_numeric_session_id(raw);
            assert!(matches!(error, Err(AcpError::InvalidParams(_))), "{raw}");
        }
    }

    #[tokio::test]
    async fn only_a_missing_session_is_reported_as_missing() {
        let (dir, _silent, backend, session_id) = silent_session("missing").await;
        backend.shutdown_all().await;

        let error = backend.load_session(load_params("sess-99")).await;
        assert!(matches!(error, Err(AcpError::SessionNotFound(_))));
        let error = backend
            .load_session(LoadSessionParams {
                cwd: Some(dir.join("not found").to_str().unwrap().to_owned()),
                ..load_params(&session_id)
            })
            .await;
        assert!(matches!(error, Err(AcpError::Io(_))), "{error:?}");
        let error = backend
            .load_session(LoadSessionParams {
                branch_id: Some(77),
                ..load_params(&session_id)
            })
            .await;
        assert!(
            matches!(error, Err(AcpError::InvalidParams(_))),
            "{error:?}"
        );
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
        let backend = Arc::new(LiveAcpBackend::new(cfg, None, opts));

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
