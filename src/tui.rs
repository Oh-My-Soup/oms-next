//! The terminal UI of `oms-next`, on top of `oms-frontend-tui`.
//!
//! The interface runs in the terminal. A worker task owns the runtime and does what the user asks
//! for, one request after the other: prompts, slash commands and changes of settings. Approval
//! requests take another way, straight from the runtime to the keyboard of the user (R16).

#![forbid(unsafe_code)]

mod actions;
mod actions_extra;
mod clipboard;
mod commands;
mod commands_extra;
mod export;
#[cfg(feature = "tool-board")]
mod forum;
mod history;
mod host_ui;
mod live_stack;
mod model_commands;
mod own_turns;
mod prompt;
mod reports;
mod security;
mod session_commands;
mod session_list;
mod settings;
mod side_commands;
mod stack_switch;
mod startup;
#[cfg(feature = "mesh")]
mod swarm;
#[cfg(test)]
#[cfg(feature = "provider-ollama")]
mod test_worker;
#[cfg(test)]
#[cfg(feature = "provider-ollama")]
mod tests;
mod ui;
mod usage;
mod worker;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use oms_contracts::{BranchId, RunId, SessionHeader, SessionId};
use oms_frontend_tui::{
    ComposerShapeId, InteractiveRuntimeUpdate, InteractiveTuiSession, OmsTheme, SettingsSnapshot,
    StatusBarPreset, SymbolPreset, ThinkingEffort, TrustedTuiApprovalChannel, UiChromeConfig,
    UntrustedFrontendUiHandle, ViewportMode, WorkerRequest,
};
use oms_platform_user::home_dir;
use oms_runtime::AutoApproveTrustedChannel;
use oms_sdk::TrustedApprovalChannel;
use tokio::sync::{mpsc, watch};

pub use self::host_ui::HostUiBroker;
use self::{
    clipboard::run_clipboard,
    host_ui::{HostUiPort, run_host_ui_router},
    live_stack::LiveStackHandle,
    own_turns::OwnTurns,
    session_commands::{announce_session, send_session_list},
    settings::{SettingValue, send_settings},
    stack_switch::SessionTarget,
    startup::{Opening, open_first_session, open_without_runtime},
    ui::Ui,
    usage::SessionUsage,
    worker::run_worker,
};
use crate::{
    config::{
        ApprovalModeChoice, ExecutionModeChoice, OmsNextConfig, OmsResult, detect_git_status,
    },
    ops::print_notices,
    runtime_stack::{MeshKeeper, RuntimeLaunchOptions, SESSION_SAVE_LIMIT, scrub_with_redactor},
    session_resume::{
        FROM_ELSEWHERE, NOTHING_SAVED, SessionOrigin, SessionRequest, choose_session,
        open_session_store,
    },
    termination::{CANCELLED_TURN_LIMIT, interrupted_unless_editor_active},
};

const LEAN_CORE_MODEL_LABEL: &str = "lean core (run /provider or oms-next init)";
const OFFLINE_MODEL_LABEL: &str = "offline";
/// While the user chooses a session, no runtime was started.
const NO_SESSION_LABEL: &str = "no session yet";
const OFFLINE_REASON: &str = "Started with `--offline`, so no model answers. Commands that only show or change something work. `/provider <name>` starts a model.";

/// How long an approval request waits for the user.
const APPROVAL_LIMIT: Duration = Duration::from_secs(300);
/// Updates of the runtime that can wait for the next frame.
const UPDATE_QUEUE: usize = 1024;
/// Requests of the user that can wait while a turn runs.
const REQUEST_QUEUE: usize = 32;

/// The session that the terminal UI starts with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstSession {
    Open(SessionRequest),
    /// The user chooses from the list of saved sessions.
    Choose,
}

/// What the terminal UI is started with.
#[derive(Debug, Clone)]
pub struct TuiLaunch {
    pub opts: RuntimeLaunchOptions,
    pub session: FirstSession,
    /// Start without a model.
    pub offline: bool,
    pub theme: Option<String>,
    pub shape: Option<String>,
}

/// The options of the command line, without those that the user has replaced by a saved setting.
#[derive(Debug, Clone)]
struct LaunchFlags {
    opts: RuntimeLaunchOptions,
    theme: Option<String>,
    shape: Option<String>,
}

impl LaunchFlags {
    /// Put the look into `cfg` that the interface has: from the command line, or else from the
    /// config. An unknown one gives the default.
    fn apply_look(&self, cfg: &mut OmsNextConfig) {
        cfg.theme = self
            .theme
            .as_deref()
            .and_then(OmsTheme::builtin)
            .or_else(|| OmsTheme::builtin(&cfg.theme))
            .map_or_else(|| "dark".to_owned(), |theme| theme.name);
        self.shape
            .as_deref()
            .and_then(ComposerShapeId::parse)
            .or_else(|| ComposerShapeId::parse(&cfg.composer_shape))
            .unwrap_or(ComposerShapeId::Band)
            .as_str()
            .clone_into(&mut cfg.composer_shape);
    }
}

/// What the worker works with.
struct TuiWorkerState {
    /// The config in effect.
    cfg: OmsNextConfig,
    /// The path from `--config`.
    config_path: Option<PathBuf>,
    /// The options in effect. They win over the config, and name the open session.
    opts: RuntimeLaunchOptions,
    launch: LaunchFlags,
    approval_impl: Arc<dyn TrustedApprovalChannel>,
    ui: Ui,
    /// R16-isolated non-security `HostUiRequest`/`HostUiResponse` bridge shared with the router.
    host_ui: HostUiPort,
    /// Monotonic counter generating unique non-security `HostUiRequest` IDs.
    next_host_ui_id: u64,
    /// The run that the user cancels with `Esc`.
    turn_cancel_rx: watch::Receiver<Option<RunId>>,
    active: Option<LiveStackHandle>,
    /// Keeps the swarm of the session while the runtime is replaced.
    mesh: MeshKeeper,
    own_turns: OwnTurns,
    current_effort: ThinkingEffort,
    offline: bool,
    /// Why no model runs. `None` also before the first one was started.
    offline_reason: Option<String>,
    /// Whether the last command was to open another session or branch, and did not. What the user
    /// has sent after it must not reach the one that is still open.
    missed_session: bool,
    usage: SessionUsage,
    /// Notices of the last start, which the user has seen.
    seen_notices: Vec<String>,
    /// The number of the last change of a setting that was dealt with.
    applied_change: u64,
    /// Why it did not work.
    setting_problem: Option<String>,
    /// Settings in effect that are not in the config file, because it could not be written.
    unsaved: Vec<SettingValue>,
    sent_settings: Option<SettingsSnapshot>,
    /// Last non-empty user prompt submitted in this session (backing `RetryLastTurn`).
    last_user_prompt: Option<String>,
    /// Operator-attached labels on conversation tree entry IDs (`/tree`).
    tree_labels: BTreeMap<u64, String>,
    /// Operator-pinned session IDs in the `/resume` picker.
    pinned_sessions: BTreeSet<SessionId>,
}

impl TuiWorkerState {
    /// The session and the branch that are open. Without a runtime there can be none.
    fn open_session(&self) -> Option<(SessionId, BranchId)> {
        if let Some(live) = &self.active {
            return Some((live.stack.session_id, live.stack.branch_id));
        }
        if !self.opts.require_existing_session {
            return None;
        }
        Some((
            SessionId::new(self.opts.session_id?),
            BranchId::new(self.opts.branch_id?),
        ))
    }

    /// Whether `session` is open here, and no other program has opened it since. One that was
    /// taken over must be resumed before it can go on.
    fn is_open(&self, session: &SessionHeader) -> bool {
        let is_same = self
            .open_session()
            .is_some_and(|(session_id, _)| session_id == session.session_id);
        is_same
            && self.active.as_ref().is_none_or(|live| {
                live.stack.coordinator.writer_lease_epoch() == session.lease_epoch
            })
    }

    /// The number and the title of the open session.
    fn session_name(&self) -> String {
        let Some((session_id, _)) = self.open_session() else {
            return "none".to_owned();
        };
        let title = match &self.active {
            Some(live) => live.stack.coordinator.store().get_title(session_id).ok(),
            None => open_session_store(&self.opts.data_dir)
                .ok()
                .flatten()
                .and_then(|store| store.get_title(session_id).ok()),
        };
        match title.flatten() {
            Some(title) => format!("#{} “{}”", session_id.as_u64(), self.redact(&title)),
            None => format!("#{}", session_id.as_u64()),
        }
    }

    fn mode(&self) -> ExecutionModeChoice {
        self.active.as_ref().map_or_else(
            || self.opts.mode_override.unwrap_or(self.cfg.mode),
            |live| live.stack.mode,
        )
    }

    /// The effort that the options or the config ask for.
    fn configured_effort(&self) -> ThinkingEffort {
        self.opts
            .thinking_effort_override
            .as_deref()
            .and_then(ThinkingEffort::parse)
            .or_else(|| ThinkingEffort::parse(&self.cfg.thinking_effort))
            .unwrap_or(ThinkingEffort::High)
    }

    /// The approval mode and what it means.
    fn approval_text(&self) -> String {
        let mode = self.opts.approval_mode(&self.cfg);
        let meaning = match mode {
            ApprovalModeChoice::Default => {
                "asks before a tool writes, runs a program or uses the network"
            }
            ApprovalModeChoice::PromptAll => "asks before every tool",
            ApprovalModeChoice::Yolo => "never asks, except for restricted paths",
        };
        let answered = if self.opts.auto_approve {
            ", and `--auto-approve` answers every question"
        } else {
            ""
        };
        format!("{}: {meaning}{answered}", mode.as_str())
    }

    /// What the interface shows in place of a model while none runs.
    fn idle_label(&self) -> &'static str {
        if self.offline {
            OFFLINE_MODEL_LABEL
        } else {
            LEAN_CORE_MODEL_LABEL
        }
    }

    /// `text` without the secrets of the running provider.
    fn redact(&self, text: &str) -> String {
        match &self.active {
            Some(live) => scrub_with_redactor(&live.stack.redactor, text),
            None => text.to_owned(),
        }
    }

    /// Show and note how many tokens the context has now.
    async fn set_context_tokens(&mut self, tokens: u64) {
        self.usage.set_context_tokens(tokens);
        self.ui
            .send(InteractiveRuntimeUpdate::Telemetry {
                tok_per_sec: None,
                context_used_tokens: Some(tokens),
            })
            .await;
    }
}

/// Run the terminal UI until the user leaves it.
///
/// It also starts without a provider, and then tells how to get one.
pub async fn run_interactive_tui(
    mut cfg: OmsNextConfig,
    config_path: Option<PathBuf>,
    launch: TuiLaunch,
) -> OmsResult<()> {
    let TuiLaunch {
        mut opts,
        session,
        offline,
        theme,
        shape,
    } = launch;
    let flags = LaunchFlags {
        opts: opts.clone(),
        theme,
        shape,
    };
    flags.apply_look(&mut cfg);
    let mut security_notices =
        cfg.sanitize_workspace_config(config_path.as_deref(), &opts.workspace);
    let project_report = cfg.apply_project_config(&opts.workspace)?;
    security_notices.extend(project_report.notices());
    // This fails before the terminal changes.
    let origin = match session {
        FirstSession::Open(request) => Some(choose_session(request, &mut opts)?),
        FirstSession::Choose => None,
    };

    let (approval_channel, approval_driver, _unused_untrusted_handle) =
        TrustedTuiApprovalChannel::new_isolated(32, APPROVAL_LIMIT);
    // R16: physically separated non-security HostUiRequest/HostUiResponse channel.
    let (untrusted_ui_handle, host_ui_rx) = UntrustedFrontendUiHandle::new_channel(32);
    let host_ui_broker = Arc::new(HostUiBroker::new());
    let approval_impl: Arc<dyn TrustedApprovalChannel> = if opts.auto_approve {
        Arc::new(AutoApproveTrustedChannel)
    } else {
        Arc::new(approval_channel)
    };
    let (update_tx, update_rx) = mpsc::channel(UPDATE_QUEUE);
    // One queue keeps prompts, commands and settings in the order in which the user sent them.
    let (request_tx, request_rx) = mpsc::channel::<WorkerRequest>(REQUEST_QUEUE);
    let (unused_prompt_tx, _unused_prompt_rx) = mpsc::channel::<String>(1);
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    // The worker is busy while a turn runs, so a request to cancel it has its own channel.
    let (turn_cancel_tx, turn_cancel_rx) = watch::channel(None);
    let (clipboard_tx, clipboard_rx) = mpsc::channel::<String>(1);

    let ui = Ui::new(update_tx);
    let host_ui = HostUiPort::new(Arc::clone(&host_ui_broker), ui.sender().clone());
    let mut state = TuiWorkerState {
        cfg,
        config_path,
        opts,
        launch: flags,
        approval_impl,
        ui: ui.clone(),
        host_ui,
        next_host_ui_id: 1,
        turn_cancel_rx,
        active: None,
        mesh: MeshKeeper::from_environment(),
        own_turns: OwnTurns::default(),
        current_effort: ThinkingEffort::High,
        offline,
        offline_reason: offline.then(|| OFFLINE_REASON.to_owned()),
        missed_session: false,
        usage: SessionUsage::default(),
        seen_notices: Vec::new(),
        applied_change: 0,
        setting_problem: None,
        unsaved: Vec::new(),
        sent_settings: None,
        last_user_prompt: None,
        tree_labels: BTreeMap::new(),
        pinned_sessions: BTreeSet::new(),
    };
    state.current_effort = state.configured_effort();
    let (git_branch, git_dirty) = detect_git_status(&state.opts.workspace).await;
    let chrome = UiChromeConfig {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        model_label: NO_SESSION_LABEL.to_owned(),
        thinking_effort: state.current_effort,
        cwd_display: state.opts.workspace.to_string_lossy().into_owned(),
        home_dir: home_dir().and_then(|dir| dir.into_os_string().into_string().ok()),
        git_branch,
        git_dirty,
        composer_shape: ComposerShapeId::parse(&state.cfg.composer_shape)
            .unwrap_or(ComposerShapeId::Band),
        theme_name: state.cfg.theme.clone(),
        symbol_preset: state
            .cfg
            .symbol_preset
            .as_deref()
            .and_then(SymbolPreset::parse)
            .unwrap_or_default(),
        status_bar_preset: state
            .cfg
            .status_preset
            .as_deref()
            .and_then(StatusBarPreset::parse)
            .unwrap_or_default(),
        viewport_mode: state
            .cfg
            .viewport_mode
            .as_deref()
            .and_then(ViewportMode::parse)
            .unwrap_or_default(),
        vim_mode: state.cfg.vim_mode,
        collapse_read_groups: state.cfg.read_group_collapse,
        ..UiChromeConfig::default()
    };
    // The interface shows what this sends in its first frame.
    let must_choose = !start(&mut state, origin, &mut shutdown_rx).await;
    for notice in security_notices {
        state.ui.warning("SECURITY", notice).await;
    }
    send_settings(&mut state).await;

    let host_ui_shutdown_rx = shutdown_rx.clone();
    let worker_handle = tokio::spawn(run_worker(state, request_rx, shutdown_rx));
    let clipboard_handle = tokio::spawn(run_clipboard(clipboard_rx, ui));
    let host_ui_handle = tokio::spawn(run_host_ui_router(
        host_ui_rx,
        Arc::clone(&host_ui_broker),
        host_ui_shutdown_rx,
    ));
    let mut tui_session =
        InteractiveTuiSession::new(chrome, approval_driver, update_rx, unused_prompt_tx)
            .with_untrusted_ui_handle(untrusted_ui_handle)
            .with_worker_request_tx(request_tx)
            .with_turn_cancel_tx(turn_cancel_tx)
            .with_clipboard_tx(clipboard_tx);
    if must_choose {
        tui_session = tui_session.with_session_picker();
    }

    let editor_active = tui_session.external_editor_active_flag();
    // Dropping `run_terminal` restores the terminal. Ctrl-C is a key press here, so SIGINT only
    // comes from another process (or the foreground external editor, while `editor_active` is true).
    let run_res = tokio::select! {
        biased;
        message = interrupted_unless_editor_active(editor_active) => Err(message),
        res = tui_session.run_terminal() => {
            res.map_err(|error| format!("interactive TUI session error: {error}"))
        }
    };

    // The worker cancels a running turn and closes the runtime.
    drop(tui_session);
    shutdown_tx.send_replace(true);
    clipboard_handle.abort();
    host_ui_handle.abort();
    let abort_handle = worker_handle.abort_handle();
    match tokio::time::timeout(CANCELLED_TURN_LIMIT + SESSION_SAVE_LIMIT, worker_handle).await {
        Ok(Ok(notice)) => print_notices(notice.as_slice()),
        Ok(Err(_)) => {}
        Err(_) => abort_handle.abort(),
    }

    run_res
}

/// Open the first session. `origin` says which one `state.opts` name. Returns `false` if the user
/// has to choose one.
async fn start(
    state: &mut TuiWorkerState,
    origin: Option<SessionOrigin>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    let origin = match origin {
        Some(origin) => origin,
        None => match send_session_list(state).await {
            Some(0) => SessionOrigin::NothingSaved,
            Some(_) => return false,
            None => SessionOrigin::New,
        },
    };
    let target = match (origin, state.opts.session_id, state.opts.branch_id) {
        (SessionOrigin::Resumed { .. }, Some(session_id), Some(branch_id)) => {
            SessionTarget::Existing {
                session_id: SessionId::new(session_id),
                branch_id: BranchId::new(branch_id),
            }
        }
        _ => SessionTarget::Keep,
    };
    let opening = if state.offline {
        open_without_runtime(state, target).await;
        state.ui.info("OFFLINE", OFFLINE_REASON).await;
        Opening::HistoryOnly
    } else {
        open_first_session(state, target, shutdown_rx).await
    };
    if target != SessionTarget::Keep {
        announce_session(state, opening).await;
    }
    match origin {
        SessionOrigin::New
        | SessionOrigin::Resumed {
            is_from_elsewhere: false,
        } => {}
        SessionOrigin::NothingSaved => {
            state.ui.info("RESUME", NOTHING_SAVED).await;
        }
        SessionOrigin::Resumed {
            is_from_elsewhere: true,
        } => {
            state.ui.warning("RESUME", FROM_ELSEWHERE).await;
        }
    }
    true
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
