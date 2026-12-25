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

/// Optional goal-mode budget limits passed from CLI flags (`--max-time`, `--warn-cost`,
/// `--max-cost`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GoalLaunchBudget {
    pub max_wall_clock_ms: Option<u64>,
    pub warn_cost_micros_usd: Option<u64>,
    pub max_cost_micros_usd: Option<u64>,
}

/// Parse a wall-clock duration flag (e.g. `30s`, `10m`, `2h`, `5000ms`) into milliseconds.
pub fn parse_duration_ms_flag(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("duration must not be empty".to_owned());
    }
    let (digits, mult) = if let Some(num) = trimmed.strip_suffix("ms") {
        (num.trim(), 1u64)
    } else if let Some(num) = trimmed.strip_suffix('s') {
        (num.trim(), 1_000u64)
    } else if let Some(num) = trimmed.strip_suffix('m') {
        (num.trim(), 60_000u64)
    } else if let Some(num) = trimmed.strip_suffix('h') {
        (num.trim(), 3_600_000u64)
    } else {
        (trimmed, 1_000u64)
    };
    let value: u64 = digits
        .parse()
        .map_err(|_| format!("invalid duration `{raw}` (expected e.g. `30s`, `15m`, `1h`)"))?;
    if value == 0 {
        return Err(format!("duration `{raw}` must be greater than zero"));
    }
    value
        .checked_mul(mult)
        .ok_or_else(|| format!("duration `{raw}` overflows millisecond bounds"))
}

/// Parse a USD budget flag (e.g. `0.50`, `$2.50`, `5`) into exact integer micro-USD.
pub fn parse_usd_micros_flag(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim().strip_prefix('$').unwrap_or(raw.trim()).trim();
    if trimmed.is_empty() {
        return Err("cost limit must not be empty".to_owned());
    }
    let mut parts = trimmed.split('.');
    let whole_str = parts.next().unwrap_or("");
    let frac_str = parts.next();
    if parts.next().is_some() {
        return Err(format!("invalid USD cost `{raw}`"));
    }
    let whole: u64 = if whole_str.is_empty() {
        0
    } else {
        whole_str
            .parse()
            .map_err(|_| format!("invalid USD cost `{raw}`"))?
    };
    let frac_micros: u64 = if let Some(frac) = frac_str {
        if frac.len() > 6 || !frac.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(format!(
                "invalid USD cost `{raw}` (up to 6 decimal places supported)"
            ));
        }
        let mut padded = frac.to_owned();
        while padded.len() < 6 {
            padded.push('0');
        }
        padded
            .parse()
            .map_err(|_| format!("invalid USD cost `{raw}`"))?
    } else {
        0
    };
    let total = whole
        .checked_mul(1_000_000)
        .and_then(|micros| micros.checked_add(frac_micros))
        .ok_or_else(|| format!("USD cost `{raw}` overflows micro-USD bounds"))?;
    if total == 0 {
        return Err(format!("USD cost `{raw}` must be greater than zero"));
    }
    Ok(total)
}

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
    pub goal_budget: GoalLaunchBudget,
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
