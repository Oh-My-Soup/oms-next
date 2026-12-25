//! How a program wants a session to start.

use std::path::{Path, PathBuf};

use crate::{
    config::{
        ApprovalModeChoice, ExecutionModeChoice, MemoryBackendChoice, ObserverChoice,
        OmsNextConfig, ToolPackPreset,
    },
    mesh_options::MeshOptions,
    providers::Routing,
};

/// Options controlling how a durable session is started or resumed.
#[derive(Debug, Clone)]
pub struct RuntimeLaunchOptions {
    pub workspace: PathBuf,
    pub data_dir: PathBuf,
    pub explicit_data_dir: bool,
    pub session_id: Option<u64>,
    pub branch_id: Option<u64>,
    pub require_existing_session: bool,
    pub provider_override: Option<String>,
    pub model_override: Option<String>,
    pub endpoint_override: Option<String>,
    pub thinking_effort_override: Option<String>,
    /// What the session already runs on. It wins over the provider, the model and the endpoint
    /// here and in the config.
    pub routing: Routing,
    pub tools_override: Option<ToolPackPreset>,
    pub memory_override: Option<MemoryBackendChoice>,
    pub observer_override: Option<ObserverChoice>,
    pub mode_override: Option<ExecutionModeChoice>,
    pub goal_override: Option<String>,
    /// Answer yes to every question, also for restricted paths.
    pub auto_approve: bool,
    pub approval_mode_override: Option<ApprovalModeChoice>,
    pub explicit_store_modules: Vec<String>,
    pub oms_agent_dir: Option<PathBuf>,
    /// Override `$HOME` for context discovery (used by tests to stay isolated from host
    /// `~/.agents/skills`, `CS-51`).
    pub context_home_dir: Option<PathBuf>,
    /// How the swarm of the session reaches other machines.
    pub mesh: MeshOptions,
}

impl RuntimeLaunchOptions {
    /// When the agent asks before it uses a tool.
    pub fn approval_mode(&self, cfg: &OmsNextConfig) -> ApprovalModeChoice {
        self.approval_mode_override.unwrap_or(cfg.approval_mode)
    }

    /// The directory of the model catalog, if it is not the usual one.
    pub(crate) fn agent_dir<'a>(&'a self, cfg: &'a OmsNextConfig) -> Option<&'a Path> {
        self.oms_agent_dir
            .as_deref()
            .or_else(|| cfg.oms_agent_dir.as_deref().map(Path::new))
    }

    /// Whether ordinary calls run without anybody being asked. Then nobody sees which rights a
    /// call wants, so the tools get no more than the config allows.
    pub(crate) fn approves_unseen(&self, cfg: &OmsNextConfig) -> bool {
        self.auto_approve
            || match self.approval_mode(cfg) {
                ApprovalModeChoice::Yolo => true,
                ApprovalModeChoice::Default | ApprovalModeChoice::PromptAll => false,
            }
    }

    /// What to tell a user who gave no option for it: the config lets tools run without a question.
    pub fn config_yolo_notice(&self, cfg: &OmsNextConfig) -> Option<&'static str> {
        let is_from_config = self.approval_mode_override.is_none() && !self.auto_approve;
        (is_from_config && self.approves_unseen(cfg)).then_some(
            "The config has `approval_mode = \"yolo\"`, so tools run without a question, except for restricted paths.",
        )
    }
}
