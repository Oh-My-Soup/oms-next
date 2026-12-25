//! A worker for tests, with a model that answers every prompt in the same way.

#[path = "../../tests/support/ollama.rs"]
mod ollama;
#[path = "../../tests/support/ollama_server.rs"]
pub(super) mod ollama_server;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
    sync::Arc,
};

use oms_frontend_tui::{
    InteractiveRuntimeUpdate, NoticeLevel, SettingChange, SettingKey, SettingsSnapshot,
    ThinkingEffort,
};
use oms_runtime::AutoApproveTrustedChannel;
use tokio::sync::{mpsc, watch};

pub(super) use self::ollama::ANSWER;
use self::ollama::serve_answers;
use super::{
    HostUiBroker, HostUiPort, LaunchFlags, TuiWorkerState,
    actions::ActionOutcome,
    commands::handle_runtime_command,
    live_stack::teardown_live_stack,
    own_turns::OwnTurns,
    prompt::handle_user_prompt,
    settings::{SettingChanges, apply_setting_changes, snapshot},
    stack_switch::SessionTarget,
    startup::{Opening, open_first_session},
    ui::Ui,
    usage::SessionUsage,
};
use crate::{
    config::{MemoryBackendChoice, ObserverChoice, OmsNextConfig, ToolPackPreset},
    mesh_options::MeshOptions,
    providers::Routing,
    runtime_stack::{ActiveRuntimeStack, MeshKeeper, RuntimeLaunchOptions},
};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct SeenNotice {
    pub(super) level: NoticeLevel,
    pub(super) code: String,
    pub(super) message: String,
}

impl SeenNotice {
    pub(super) fn is_error(&self) -> bool {
        self.level == NoticeLevel::Error
    }
}

pub(super) struct TestWorker {
    /// Holds the workspace, the data and the config. It is also the directory of the catalog.
    pub(super) dir: PathBuf,
    pub(super) state: TuiWorkerState,
    updates: mpsc::Receiver<InteractiveRuntimeUpdate>,
    shutdown_rx: watch::Receiver<bool>,
    _shutdown_tx: watch::Sender<bool>,
}

impl TestWorker {
    /// A worker without a running model, for the config `config.toml` in its own directory.
    pub(super) fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("oms-next-tui-{label}-{}", std::process::id()));
        fs::create_dir_all(dir.join("workspace")).unwrap();
        let config_path = dir.join("config.toml");
        let cfg = OmsNextConfig {
            tools: "none".to_owned(),
            memory: MemoryBackendChoice::Off,
            observer: ObserverChoice::Off,
            ..OmsNextConfig::default()
        };
        cfg.save_to_path(&config_path).unwrap();
        let opts = RuntimeLaunchOptions {
            workspace: dir.join("workspace"),
            data_dir: dir.join("data"),
            explicit_data_dir: true,
            session_id: None,
            branch_id: None,
            require_existing_session: false,
            provider_override: Some("ollama".to_owned()),
            model_override: Some("first".to_owned()),
            endpoint_override: Some(serve_answers()),
            thinking_effort_override: None,
            routing: Routing::default(),
            tools_override: Some(ToolPackPreset::None),
            memory_override: None,
            observer_override: None,
            mode_override: None,
            goal_override: None,
            goal_budget: crate::runtime_stack::GoalLaunchBudget::default(),
            auto_approve: false,
            approval_mode_override: None,
            explicit_store_modules: Vec::new(),
            oms_agent_dir: Some(dir.clone()),
            context_home_dir: Some(dir.join("home")),
            mesh: MeshOptions::default(),
        };
        let (update_tx, updates) = mpsc::channel(1024);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let ui = Ui::new(update_tx);
        let host_ui = HostUiPort::new(Arc::new(HostUiBroker::new()), ui.sender().clone());
        let state = TuiWorkerState {
            cfg,
            config_path: Some(config_path),
            launch: LaunchFlags {
                opts: opts.clone(),
                theme: None,
                shape: None,
            },
            opts,
            approval_impl: Arc::new(AutoApproveTrustedChannel),
            ui,
            host_ui,
            next_host_ui_id: 1,
            turn_cancel_rx: watch::channel(None).1,
            active: None,
            mesh: MeshKeeper::default(),
            own_turns: OwnTurns::default(),
            current_effort: ThinkingEffort::High,
            offline: false,
            offline_reason: None,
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
        Self {
            dir,
            state,
            updates,
            shutdown_rx,
            _shutdown_tx: shutdown_tx,
        }
    }

    /// Start the runtime with a new session.
    pub(super) async fn start(&mut self) {
        let opening =
            open_first_session(&mut self.state, SessionTarget::Keep, &mut self.shutdown_rx).await;
        assert_eq!(opening, Opening::Running, "{:?}", self.notices());
    }

    pub(super) fn stack(&self) -> &ActiveRuntimeStack {
        &self.state.active.as_ref().unwrap().stack
    }

    /// Run a command and return its notices.
    pub(super) async fn run(&mut self, command: &str) -> Vec<SeenNotice> {
        self.updates();
        self.run_keeping(command, &mut Vec::new()).await
    }

    /// Run a command, add what it sends to `updates`, and return its notices.
    pub(super) async fn run_keeping(
        &mut self,
        command: &str,
        updates: &mut Vec<InteractiveRuntimeUpdate>,
    ) -> Vec<SeenNotice> {
        let outcome = handle_runtime_command(&mut self.state, command, &mut self.shutdown_rx).await;
        assert!(
            !matches!(outcome, ActionOutcome::Ending),
            "{command}: unexpected shutdown"
        );
        updates.extend(self.updates());
        notices(updates.clone())
    }

    /// Run a command and return its raw [`ActionOutcome`] alongside emitted notices.
    pub(super) async fn run_outcome(&mut self, command: &str) -> (ActionOutcome, Vec<SeenNotice>) {
        self.updates();
        let outcome = handle_runtime_command(&mut self.state, command, &mut self.shutdown_rx).await;
        (outcome, self.notices())
    }

    /// Run a command that has one notice, and return its text.
    pub(super) async fn answer(&mut self, command: &str, level: NoticeLevel) -> String {
        let mut notices = self.run(command).await;
        assert_eq!(notices.len(), 1, "{command}: {notices:?}");
        let notice = notices.remove(0);
        assert_eq!(notice.level, level, "{command}: {notice:?}");
        notice.message
    }

    pub(super) async fn prompt(&mut self, prompt: &str) {
        let prompt = prompt.to_owned();
        assert!(!handle_user_prompt(&mut self.state, prompt, &mut self.shutdown_rx).await);
    }

    /// Choose another value in the settings, and return the notices of it.
    pub(super) async fn change(&mut self, key: SettingKey, value: &str) -> Vec<SeenNotice> {
        self.updates();
        let change = SettingChange {
            number: self.state.applied_change + 1,
            value: value.to_owned(),
        };
        let changes = SettingChanges::new(key, change);
        assert!(!apply_setting_changes(&mut self.state, changes, &mut self.shutdown_rx).await);
        self.notices()
    }

    pub(super) fn settings(&self) -> SettingsSnapshot {
        snapshot(&self.state)
    }

    pub(super) fn saved_config(&self) -> OmsNextConfig {
        OmsNextConfig::load_from_path(&self.dir.join("config.toml")).unwrap()
    }

    /// The updates that the interface did not take yet.
    pub(super) fn updates(&mut self) -> Vec<InteractiveRuntimeUpdate> {
        std::iter::from_fn(|| self.updates.try_recv().ok()).collect()
    }

    fn notices(&mut self) -> Vec<SeenNotice> {
        notices(self.updates())
    }

    pub(super) async fn close(mut self) {
        Box::pin(teardown_live_stack(self.state.active.take())).await;
        // Windows cannot delete files that are open.
        drop(self.state);
        fs::remove_dir_all(&self.dir).unwrap();
    }

    /// Its folder, what it works with, and what it tells the interface.
    pub(super) fn into_parts(
        self,
    ) -> (
        PathBuf,
        TuiWorkerState,
        mpsc::Receiver<InteractiveRuntimeUpdate>,
    ) {
        (self.dir, self.state, self.updates)
    }
}

pub(super) fn notices(updates: Vec<InteractiveRuntimeUpdate>) -> Vec<SeenNotice> {
    updates
        .into_iter()
        .filter_map(|update| match update {
            InteractiveRuntimeUpdate::Notice {
                level,
                code,
                message,
            } => Some(SeenNotice {
                level,
                code,
                message,
            }),
            _ => None,
        })
        .collect()
}
