//! Persistent, secret-free user profile (`~/.config/oms-next/config.toml`),
//! workspace/data-dir resolution, and atomic `0o600` file persistence.
//!
//! # Security Invariants
//! - Raw API keys and tokens are NEVER stored in `config.toml`; only provider IDs,
//!   model IDs, endpoint URLs, and environment variable names or `~/.oms/agent/`
//!   catalog references are persisted.
//! - Sensitive files (`0o600`) are written atomically via temp file + `O_NOFOLLOW`
//!   symlink check + rename.
//! - Launching from `$HOME` automatically protects `$HOME` from being registered as
//!   an unrestricted filesystem tool root (`expose_workspace_root = false`).

#![forbid(unsafe_code)]

use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use oms_contracts::ExecutionContextScope;
use oms_store::project_context_scope;
use serde::{Deserialize, Serialize};

/// Result alias used across `oms-next`.
pub type OmsResult<T> = Result<T, String>;

/// Active memory backend selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum MemoryBackendChoice {
    /// Verus-backed Mnemopi cognitive memory (SQLite WAL + FTS5 + 5-voice RRF + belief ledger).
    #[default]
    Mnemopi,
    /// Lightweight local session memory (`oms-memory-local`).
    Local,
    /// Disable persistent memory recall.
    Off,
}

impl MemoryBackendChoice {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "mnemopi" => Some(Self::Mnemopi),
            "local" => Some(Self::Local),
            "off" | "none" => Some(Self::Off),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mnemopi => "mnemopi",
            Self::Local => "local",
            Self::Off => "off",
        }
    }
}

/// Active trajectory observer selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ObserverChoice {
    /// Non-blocking redacted `ObservationalObserver` (local outbox or WebSocket ingest).
    #[default]
    Observational,
    /// Disable trajectory observer.
    Off,
}

impl ObserverChoice {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "observational" | "on" => Some(Self::Observational),
            "off" | "none" => Some(Self::Off),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Observational => "observational",
            Self::Off => "off",
        }
    }
}

/// Active agent execution mode (mapped to `oms-middleware-core::AgentMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ExecutionModeChoice {
    #[default]
    Normal,
    Plan,
    Explore,
}

impl ExecutionModeChoice {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "normal" | "default" | "code" => Some(Self::Normal),
            "plan" => Some(Self::Plan),
            "explore" | "readonly" | "read-only" => Some(Self::Explore),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Plan => "plan",
            Self::Explore => "explore",
        }
    }
}

/// Built-in tool pack preset or explicit tool list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum ToolPackPreset {
    /// Workspace files + Verus-verified Beads/Board + approval-gated shell.
    #[default]
    Standard,
    /// Read-only files + Beads/Board (zero shell execution).
    Safe,
    /// All compiled tool modules enabled (`files`, `shell`, `board`, `lsp`, `dap`, `re-disasm`, `ssh`, `browser`, `desktop`).
    Full,
    /// Zero built-in tools (chat-only or store-loaded `--module` tools only).
    None,
    /// Explicit comma-separated tool names (`files,board,lsp`).
    Custom(Vec<String>),
}

impl ToolPackPreset {
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        match trimmed.to_ascii_lowercase().as_str() {
            "" | "standard" | "default" => Self::Standard,
            "safe" | "readonly" | "read-only" => Self::Safe,
            "full" | "all" => Self::Full,
            "none" | "off" => Self::None,
            _ => {
                let items: Vec<String> = trimmed
                    .split(',')
                    .map(|item| item.trim().to_ascii_lowercase())
                    .filter(|item| !item.is_empty())
                    .collect();
                if items.is_empty() {
                    Self::Standard
                } else {
                    Self::Custom(items)
                }
            }
        }
    }

    pub fn display_label(&self) -> String {
        match self {
            Self::Standard => "standard (files, board, shell)".to_owned(),
            Self::Safe => "safe (files, board)".to_owned(),
            Self::Full => "full (all compiled tools)".to_owned(),
            Self::None => "none".to_owned(),
            Self::Custom(list) => format!("custom ({})", list.join(", ")),
        }
    }

    pub fn serialize_value(&self) -> String {
        match self {
            Self::Standard => "standard".to_owned(),
            Self::Safe => "safe".to_owned(),
            Self::Full => "full".to_owned(),
            Self::None => "none".to_owned(),
            Self::Custom(list) => list.join(","),
        }
    }
}

/// Persistent user configuration saved at `~/.config/oms-next/config.toml` (secret-free).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmsNextConfig {
    /// Explicitly chosen static Cargo feature modules (e.g. `["frontend-tui", "provider-anthropic", "tool-files", "memory-mnemopi"]`).
    /// Keeps the user's binary lean by compiling ONLY what they selected.
    #[serde(default = "default_enabled_modules")]
    pub enabled_modules: Vec<String>,
    /// Optional preferred provider ID (`openai`, `anthropic`, `google`, `bedrock`, `ollama`,
    /// `azure`, `vertex`, `openrouter`, `xai`, or `oms-catalog`).
    #[serde(default)]
    pub default_provider: Option<String>,
    /// Optional preferred model identifier (`provider/model[:effort]` or bare model ID).
    #[serde(default)]
    pub default_model: Option<String>,
    /// Optional reasoning/thinking effort (`off`, `minimal`, `low`, `medium`, `high`, `xhigh`).
    #[serde(default = "default_effort")]
    pub thinking_effort: String,
    /// Optional custom endpoint URL override for the default provider.
    #[serde(default)]
    pub endpoint_override: Option<String>,
    /// Memory backend (`mnemopi`, `local`, `off`). Defaults to `local` in lean builds and
    /// `mnemopi` when `memory-mnemopi` is compiled in.
    #[serde(default = "default_memory_choice")]
    pub memory: MemoryBackendChoice,
    /// Trajectory observer (`observational`, `off`). Defaults to `off` unless `observer-observational` is compiled in.
    #[serde(default = "default_observer_choice")]
    pub observer: ObserverChoice,
    /// Optional Observational WebSocket ingest URL (if unset, runs in local non-blocking outbox mode).
    #[serde(default)]
    pub observer_ws_url: Option<String>,
    /// Tool pack preset (`standard`, `safe`, `full`, `none`, or comma-separated names).
    #[serde(default = "default_tool_pack_str")]
    pub tools: String,
    /// Initial execution mode (`normal`, `plan`, `explore`).
    #[serde(default)]
    pub mode: ExecutionModeChoice,
    /// Built-in TUI theme (`dark`, `light`, `alabaster`, `amethyst`).
    #[serde(default = "default_theme")]
    pub theme: String,
    /// Built-in TUI composer shape (`band`, `box`, `claude`, `pi`, `borderless`, `rule`, `field`, `rail`).
    #[serde(default = "default_shape")]
    pub composer_shape: String,
    /// Optional custom `~/.oms/agent` catalog directory override.
    #[serde(default)]
    pub oms_agent_dir: Option<String>,
    /// Optional path to the `oms-next` source directory used by `oms-next module apply` to rebuild
    /// a tailored lean binary containing only `enabled_modules`.
    #[serde(default)]
    pub source_dir: Option<String>,
}

fn default_enabled_modules() -> Vec<String> {
    vec!["frontend-tui".to_owned()]
}

fn default_memory_choice() -> MemoryBackendChoice {
    if cfg!(feature = "memory-mnemopi") {
        MemoryBackendChoice::Mnemopi
    } else {
        MemoryBackendChoice::Local
    }
}

fn default_observer_choice() -> ObserverChoice {
    if cfg!(feature = "observer-observational") {
        ObserverChoice::Observational
    } else {
        ObserverChoice::Off
    }
}

fn default_effort() -> String {
    "high".to_owned()
}

fn default_tool_pack_str() -> String {
    "standard".to_owned()
}

fn default_theme() -> String {
    "dark".to_owned()
}

fn default_shape() -> String {
    "band".to_owned()
}

impl Default for OmsNextConfig {
    fn default() -> Self {
        Self {
            enabled_modules: default_enabled_modules(),
            default_provider: None,
            default_model: None,
            thinking_effort: default_effort(),
            endpoint_override: None,
            memory: default_memory_choice(),
            observer: default_observer_choice(),
            observer_ws_url: None,
            tools: default_tool_pack_str(),
            mode: ExecutionModeChoice::Normal,
            theme: default_theme(),
            composer_shape: default_shape(),
            oms_agent_dir: None,
            source_dir: None,
        }
    }
}

impl OmsNextConfig {
    /// Load `~/.config/oms-next/config.toml` if present, or return defaults.
    pub fn load_default() -> OmsResult<Self> {
        let Some(path) = default_config_path() else {
            return Ok(Self::default());
        };
        Self::load_from_path(&path)
    }

    /// Load a TOML config file, returning `Self::default()` if the file does not exist.
    pub fn load_from_path(path: &Path) -> OmsResult<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)
            .map_err(|error| format!("failed reading config `{}`: {error}", path.display()))?;
        toml::from_str(&raw)
            .map_err(|error| format!("failed parsing config `{}`: {error}", path.display()))
    }

    /// Atomically persist this configuration to `path` with mode `0o600`.
    pub fn save_to_path(&self, path: &Path) -> OmsResult<()> {
        let rendered = toml::to_string_pretty(self)
            .map_err(|error| format!("failed serializing oms-next config: {error}"))?;
        let header = "# oms-next configuration (secret-free — API keys are read from environment variables or ~/.oms/agent/)\n\n";
        let full = format!("{header}{rendered}");
        write_file_atomic_mode(path, full.as_bytes(), 0o600)
    }

    /// Persist to `~/.config/oms-next/config.toml`.
    pub fn save_default(&self) -> OmsResult<PathBuf> {
        let path = default_config_path().ok_or_else(|| {
            "cannot resolve config directory (HOME / XDG_CONFIG_HOME unset)".to_owned()
        })?;
        self.save_to_path(&path)?;
        Ok(path)
    }

    /// Parsed [`ToolPackPreset`] derived from `self.tools`.
    pub fn tool_pack(&self) -> ToolPackPreset {
        ToolPackPreset::parse(&self.tools)
    }
}

/// Default config file path (`$XDG_CONFIG_HOME/oms-next/config.toml` or `~/.config/oms-next/config.toml`).
pub fn default_config_path() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join("oms-next").join("config.toml"));
        }
    }
    std::env::var_os("HOME").map(|home| {
        PathBuf::from(home)
            .join(".config")
            .join("oms-next")
            .join("config.toml")
    })
}

/// Default OMS host data directory (`$XDG_DATA_HOME/oms-next` or `~/.local/share/oms-next`).
pub fn default_data_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("oms-next");
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("oms-next");
    }
    std::env::temp_dir().join("oms-next-data")
}

/// Resolve workspace security policy:
/// - Explicit `--data-dir` residing inside workspace ALWAYS fails closed.
/// - Launching bare `oms-next` directly in `$HOME` runs in `UserGlobal` scope with
///   `expose_workspace_root = false` so `$HOME` (containing grants & `~/.oms/agent/`) is never
///   exposed as an unrestricted filesystem root to tools.
/// - Normal project directories get `ExecutionContextScope::Project` and `expose_workspace_root = true`.
pub fn resolve_workspace_policy(
    workspace: &Path,
    data_dir: &Path,
    explicit_data_dir: bool,
) -> OmsResult<(ExecutionContextScope, bool)> {
    let canonical_ws = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let canonical_data = fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    let data_inside_ws = canonical_data.starts_with(&canonical_ws);

    let running_in_home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .is_some_and(|home| fs::canonicalize(&home).unwrap_or(home) == canonical_ws);

    if explicit_data_dir && data_inside_ws {
        return Err(format!(
            "unsafe --data-dir `{}` resides inside workspace `{}`; choose a data directory outside the workspace",
            data_dir.display(),
            workspace.display()
        ));
    }
    if running_in_home {
        return Ok((ExecutionContextScope::UserGlobal, false));
    }
    if data_inside_ws {
        return Err(format!(
            "OMS data directory `{}` resides inside workspace `{}`; pass --data-dir outside the workspace or run `oms-next` inside a project directory",
            data_dir.display(),
            workspace.display()
        ));
    }
    Ok((project_context_scope(&canonical_ws), true))
}

/// Atomically write `bytes` to `target` with exact Unix permission `mode`, refusing symlinks.
#[expect(
    clippy::let_underscore_must_use,
    reason = "best-effort temp file removal; the write or rename error is the one to report"
)]
pub fn write_file_atomic_mode(target: &Path, bytes: &[u8], mode: u32) -> OmsResult<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "failed creating parent directory `{}`: {error}",
                parent.display()
            )
        })?;
    }
    if let Ok(meta) = fs::symlink_metadata(target) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing to write through symlink `{}`",
                target.display()
            ));
        }
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("oms-next");
    let tmp_path =
        target.with_file_name(format!(".{file_name}.tmp.{}.{nanos}", std::process::id()));

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp_path)
        .map_err(|error| {
            format!(
                "failed creating temp file `{}`: {error}",
                tmp_path.display()
            )
        })?;
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed writing `{}`: {err}", tmp_path.display()));
    }
    drop(file);

    fs::set_permissions(&tmp_path, fs::Permissions::from_mode(mode)).map_err(|error| {
        format!(
            "failed setting permissions on `{}`: {error}",
            tmp_path.display()
        )
    })?;
    fs::rename(&tmp_path, target).map_err(|error| {
        let _ = fs::remove_file(&tmp_path);
        format!(
            "failed renaming `{}` -> `{}`: {error}",
            tmp_path.display(),
            target.display()
        )
    })?;
    Ok(())
}

/// Detect current git branch and dirty state in `workspace` (best-effort, non-blocking).
pub async fn detect_git_status(workspace: &Path) -> (Option<String>, bool) {
    let branch = tokio::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(workspace)
        .output()
        .await
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty() && name != "HEAD");

    let dirty = if branch.is_some() {
        tokio::process::Command::new("git")
            .args(["status", "--porcelain", "--untracked-files=no"])
            .current_dir(workspace)
            .output()
            .await
            .ok()
            .filter(|output| output.status.success())
            .is_some_and(|output| !output.stdout.is_empty())
    } else {
        false
    };

    (branch, dirty)
}
