//! Persistent, secret-free user profile (`~/.config/oms-next/config.toml`, on Windows
//! `%APPDATA%\oms-next\config.toml`), workspace/data-dir resolution, and atomic persistence as a
//! file that only the user can read.
//!
//! # Security Invariants
//! - Raw API keys and tokens are NEVER stored in `config.toml`; only provider IDs,
//!   model IDs, endpoint URLs, and environment variable names or `~/.oms/agent/`
//!   catalog references are persisted.
//! - Sensitive files are private from their creation on, and are written atomically via temp file +
//!   symlink check + rename.
//! - Launching from `$HOME` automatically protects `$HOME` from being registered as
//!   an unrestricted filesystem tool root (`expose_workspace_root = false`).

#![forbid(unsafe_code)]

mod project;
#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, VecDeque},
    ffi::{OsStr, OsString},
    fs,
    io::ErrorKind,
    path::{self, Component, Path, PathBuf, Prefix},
};

pub use oms_admin::{git_status::detect_git_status, private_file::write_private_file};
use oms_contracts::ExecutionContextScope;
use oms_kernel::ApprovalMode;
use oms_platform_user::{canonicalize, config_home, home_dir, shell_path};
use oms_store::project_context_scope;
use serde::{Deserialize, Serialize};

pub use self::project::{ProjectConfigRejection, ProjectConfigReport};
use crate::{
    model_presets::ModelPreset,
    tool_config::{DebugAdapterConfig, LanguageServerConfig},
};

/// Whether shell commands can run in a sandbox on this system.
pub(crate) const SHELL_SANDBOX_AVAILABLE: bool = !cfg!(windows);

/// Why the default config directory can be unknown.
pub(crate) const CONFIG_HOME_UNKNOWN: &str = if cfg!(windows) {
    "APPDATA unset"
} else {
    "HOME / XDG_CONFIG_HOME unset"
};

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
    Goal,
    Prewalk,
}

impl ExecutionModeChoice {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "normal" | "default" | "code" => Some(Self::Normal),
            "plan" => Some(Self::Plan),
            "explore" | "readonly" | "read-only" => Some(Self::Explore),
            "goal" | "guided-goal" => Some(Self::Goal),
            "prewalk" => Some(Self::Prewalk),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Plan => "plan",
            Self::Explore => "explore",
            Self::Goal => "goal",
            Self::Prewalk => "prewalk",
        }
    }

    /// Whether this execution mode enforces read-only workspace authority before handoff.
    pub const fn is_read_only(self) -> bool {
        matches!(self, Self::Plan | Self::Explore | Self::Prewalk)
    }
}

/// When the agent asks before it uses a tool.
///
/// In every mode `denied_tools` are refused, and a call on one of the `restricted_paths` asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalModeChoice {
    /// Before a call that writes, runs a program or uses the network.
    #[default]
    Default,
    /// Before every call.
    PromptAll,
    /// Never.
    Yolo,
}

impl ApprovalModeChoice {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "default" => Some(Self::Default),
            "prompt-all" | "prompt_all" => Some(Self::PromptAll),
            "yolo" => Some(Self::Yolo),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::PromptAll => "prompt-all",
            Self::Yolo => "yolo",
        }
    }

    /// The mode in the approval policy of the runtime.
    pub(crate) const fn policy_mode(self) -> ApprovalMode {
        match self {
            Self::Default => ApprovalMode::Default,
            Self::PromptAll => ApprovalMode::PromptAll,
            Self::Yolo => ApprovalMode::Yolo,
        }
    }
}

/// Whether the commands of the `shell` tool run in a sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ShellSandboxChoice {
    /// Commands can write to the workspace and a private temp directory, and have no network. A
    /// call can ask for more, which needs approval.
    #[default]
    Workspace,
    /// Commands have all rights of the user.
    Off,
}

impl ShellSandboxChoice {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "workspace" => Some(Self::Workspace),
            "off" => Some(Self::Off),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::Off => "off",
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
    /// All compiled tool modules enabled (`files`, `shell`, `board`, `lsp`, `dap`, `re-disasm`, `ssh`, `browser`, `desktop`, `mesh`).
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

    /// The text that [`Self::parse`] reads as this pack.
    pub fn to_config_text(&self) -> String {
        match self {
            Self::Standard => "standard".to_owned(),
            Self::Safe => "safe".to_owned(),
            Self::Full => "full".to_owned(),
            Self::None => "none".to_owned(),
            Self::Custom(items) => items.join(","),
        }
    }
}

/// User-level MCP discovery consent and allowlist settings (`[mcp]` in `config.toml`).
///
/// `enable_project_config` defaults to `false` (fail closed, `R13`) and can NEVER be escalated by
/// `.oms/config.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpUserConfig {
    /// Explicit user opt-in to load workspace-local `.mcp.json` / `.oms/mcp.json` files (`R13`).
    #[serde(default)]
    pub enable_project_config: bool,
    /// Optional explicit MCP server allowlist.
    ///
    /// `None` means no allowlist restriction is configured; `Some(vec![])` fails closed and
    /// denies all MCP servers (`R13`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only_mcp: Option<Vec<String>>,
}

impl McpUserConfig {
    fn is_default(&self) -> bool {
        !self.enable_project_config && self.only_mcp.is_none()
    }
}

/// Persistent user configuration saved at `~/.config/oms-next/config.toml` (secret-free).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each boolean is an independent persistent user configuration flag"
)]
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
    /// Optional reasoning/thinking effort (`off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`).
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
    /// Must be a `ws://` address; the observer stays off for `wss://`.
    #[serde(default)]
    pub observer_ws_url: Option<String>,
    /// Tool pack preset (`standard`, `safe`, `full`, `none`, or comma-separated names).
    #[serde(default = "default_tool_pack_str")]
    pub tools: String,
    /// Initial execution mode (`normal`, `plan`, `explore`).
    #[serde(default)]
    pub mode: ExecutionModeChoice,
    /// When the agent asks before it uses a tool (`default`, `prompt-all`, `yolo`). `--yolo` wins
    /// over it for one run. `--auto-approve` has no key, so that a file cannot turn it on.
    #[serde(default)]
    pub approval_mode: ApprovalModeChoice,
    /// Names of tools that are refused in every mode, also with `--yolo` and `--auto-approve`.
    #[serde(default)]
    pub denied_tools: Vec<String>,
    /// Paths that a tool may only use after approval, also with `--yolo`. Relative to the
    /// workspace, absolute, or starting with `~/`.
    #[serde(default)]
    pub restricted_paths: Vec<String>,
    /// Whether shell commands run in a sandbox (`workspace`, `off`).
    #[serde(default)]
    pub shell_sandbox: ShellSandboxChoice,
    /// Absolute path of the POSIX shell that runs shell commands. Without it, `/bin/sh`, or on
    /// Windows the `bash.exe` of Git for Windows.
    #[serde(default)]
    pub shell_program: Option<String>,
    /// The hosts that the `ssh` tool can reach with `--auto-approve` or `--yolo` (`host` or
    /// `host:port`). Without these options every host can be approved.
    #[serde(default)]
    pub ssh_hosts: Vec<String>,
    /// Origins that pages of the `browser` tool may always use. With `--auto-approve` or `--yolo`
    /// it can open no others.
    #[serde(default)]
    pub browser_origins: Vec<String>,
    /// Whether browser pages may load scripts, images and other files from any public address.
    #[serde(default)]
    pub browser_public_subresources: bool,
    /// Address (`host:port`) where nodes on other machines can join the swarm of the terminal UI.
    /// Without it no port is open.
    #[serde(default)]
    pub mesh_listen: Option<String>,
    /// Address of the control plane of a mesh that the terminal UI joins. It wins over
    /// `mesh_listen`. The invitation comes from `OMS_MESH_INVITE` and never belongs in this file.
    #[serde(default)]
    pub mesh_control_plane: Option<String>,
    /// Name of this node in the mesh.
    #[serde(default)]
    pub mesh_node_name: Option<String>,
    /// Built-in TUI theme (`dark`, `light`, `alabaster`, `amethyst`).
    #[serde(default = "default_theme")]
    pub theme: String,
    /// Built-in TUI composer shape (`band`, `box`, `claude`, `pi`, `borderless`, `rule`, `field`, `rail`).
    #[serde(default = "default_shape")]
    pub composer_shape: String,
    /// Optional TUI glyph preset (`unicode`, `ascii`, `nerd`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol_preset: Option<String>,
    /// Optional TUI status bar preset (`default`, `minimal`, `dense`, `powerline`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_preset: Option<String>,
    /// Optional TUI viewport mode (`fullscreen`, `inline`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewport_mode: Option<String>,
    /// Whether Vim modal editing is enabled in the TUI composer.
    #[serde(default, skip_serializing_if = "is_false")]
    pub vim_mode: bool,
    /// Whether consecutive `read_file` cards collapse into a grouped card in the TUI transcript.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub read_group_collapse: bool,
    /// Optional custom `~/.oms/agent` catalog directory override.
    #[serde(default)]
    pub oms_agent_dir: Option<String>,
    /// Optional path to the `oms-next` source directory used by `oms-next module apply` to rebuild
    /// a tailored lean binary containing only `enabled_modules`.
    #[serde(default)]
    pub source_dir: Option<String>,
    /// User-level explicit opt-in permitting `$HOME` as a workspace root ONLY when `data_dir`
    /// still resides strictly outside `$HOME`. Defaults to `false` (`R13`) and can NEVER be
    /// escalated by `.oms/config.toml`.
    #[serde(default)]
    pub allow_home: bool,
    /// Optional user-level OMS host data directory override. Can NEVER be set or redirected by
    /// `.oms/config.toml` (`R13`/`R19`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_dir: Option<String>,
    /// Named secret-free model presets (`--preset <name>`, `/modelpreset`). TOML tables must come
    /// after all plain values.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_presets: BTreeMap<String, ModelPreset>,
    /// User-level MCP bridge discovery settings (`R13`). TOML tables must come after all plain values.
    #[serde(default, skip_serializing_if = "McpUserConfig::is_default")]
    pub mcp: McpUserConfig,
    /// Language servers for the `lsp` tool. TOML tables must come after all plain values.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub language_servers: Vec<LanguageServerConfig>,
    /// Debug adapters for the `debug` tool.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub debug_adapters: Vec<DebugAdapterConfig>,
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

const fn default_true() -> bool {
    true
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires &bool"
)]
const fn is_false(value: &bool) -> bool {
    !*value
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires &bool"
)]
const fn is_true(value: &bool) -> bool {
    *value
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
            approval_mode: ApprovalModeChoice::default(),
            denied_tools: Vec::new(),
            restricted_paths: Vec::new(),
            shell_sandbox: ShellSandboxChoice::default(),
            shell_program: None,
            ssh_hosts: Vec::new(),
            browser_origins: Vec::new(),
            browser_public_subresources: false,
            mesh_listen: None,
            mesh_control_plane: None,
            mesh_node_name: None,
            theme: default_theme(),
            composer_shape: default_shape(),
            symbol_preset: None,
            status_preset: None,
            viewport_mode: None,
            vim_mode: false,
            read_group_collapse: true,
            oms_agent_dir: None,
            source_dir: None,
            allow_home: false,
            data_dir: None,
            model_presets: BTreeMap::new(),
            mcp: McpUserConfig::default(),
            language_servers: Vec::new(),
            debug_adapters: Vec::new(),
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
    ///
    /// Every other failure is an error: the file can hold `denied_tools` and `restricted_paths`,
    /// which must not vanish because it cannot be read.
    pub fn load_from_path(path: &Path) -> OmsResult<Self> {
        let raw = match fs::read_to_string(path) {
            Ok(raw) => raw,
            // A link to a missing file is a config that is out of reach, not one that was never
            // written.
            Err(error) if error.kind() == ErrorKind::NotFound && !path.is_symlink() => {
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(format!(
                    "failed reading config `{}`: {error}",
                    path.display()
                ));
            }
        };
        toml::from_str(&raw)
            .map_err(|error| format!("failed parsing config `{}`: {error}", path.display()))
    }

    /// Atomically persist this configuration to `path`, as a file that only the user can read.
    pub fn save_to_path(&self, path: &Path) -> OmsResult<()> {
        let rendered = toml::to_string_pretty(self)
            .map_err(|error| format!("failed serializing oms-next config: {error}"))?;
        let header = "# oms-next configuration (secret-free — API keys are read from environment variables or ~/.oms/agent/)\n\n";
        let full = format!("{header}{rendered}");
        write_private_file(&resolve_config_dir(path), full.as_bytes())
    }

    /// Persist to `~/.config/oms-next/config.toml`.
    pub fn save_default(&self) -> OmsResult<PathBuf> {
        let path = default_config_path()
            .ok_or_else(|| format!("cannot resolve config directory ({CONFIG_HOME_UNKNOWN})"))?;
        self.save_to_path(&path)?;
        Ok(path)
    }

    /// Parsed [`ToolPackPreset`] derived from `self.tools`.
    pub fn tool_pack(&self) -> ToolPackPreset {
        ToolPackPreset::parse(&self.tools)
    }

    /// Go back to the default approval mode if `yolo` comes from a file that the agent can write.
    /// Otherwise one approved command could turn off all later questions. Returns what to tell the
    /// user.
    ///
    /// `path` is the file that this config was loaded from, or `None` for the default path.
    pub fn ignore_project_yolo(
        &mut self,
        path: Option<&Path>,
        workspace: &Path,
    ) -> Option<&'static str> {
        if self.approval_mode != ApprovalModeChoice::Yolo {
            return None;
        }
        let path = path.map_or_else(default_config_path, |path| Some(path.to_path_buf()))?;
        if !is_in_workspace_with_allow_home(&path, workspace, self.allow_home) {
            return None;
        }
        self.approval_mode = ApprovalModeChoice::default();
        Some(
            "`approval_mode = \"yolo\"` in the config is ignored, because the file is in the workspace, where the agent can change it. Move the file to another place, or use `--yolo` for one run.",
        )
    }

    /// Tells the user why every shell command is refused, if this system has no sandbox for them.
    pub fn missing_shell_sandbox_notice(&self) -> Option<&'static str> {
        (!SHELL_SANDBOX_AVAILABLE && self.shell_sandbox == ShellSandboxChoice::Workspace).then_some(
            "This system has no sandbox for shell commands. A command runs only if it asks to run without one and you approve that. To run every command with all your rights, set `shell_sandbox = \"off\"` in the config.",
        )
    }
}

/// Replace a symlinked config directory by its target, for example when it is linked into a
/// dotfiles repo. The file writer refuses to write inside a symlinked directory.
fn resolve_config_dir(path: &Path) -> PathBuf {
    if let (Some(dir), Some(file_name)) = (path.parent(), path.file_name()) {
        if dir.is_symlink() {
            if let Ok(real_dir) = canonicalize(dir) {
                return real_dir.join(file_name);
            }
        }
    }
    path.to_path_buf()
}

/// Maximum symlink hops followed while resolving paths for containment checks.
///
/// Set above NTFS's `MAX_REPARSE_POINTS` (63) as well as POSIX `SYMLOOP_MAX` / Linux's
/// `MAXSYMLINKS` (40) so legitimate chains resolve instead of failing closed early.
const MAX_SYMLINK_DEPTH: usize = 64;

/// Owned path component queued for component-by-component symlink resolution.
enum OwnedComponent {
    Prefix(OsString),
    RootDir,
    CurDir,
    ParentDir,
    Normal(OsString),
}

/// Result of resolving a path component by component for workspace containment checks.
struct ResolvedPath {
    /// Resolved path (canonical through existing components, lexically normalized beyond).
    path: PathBuf,
    /// Whether resolution stepped into a normal entry beneath the checked workspace root,
    /// including through intermediate folders inside symlink targets.
    steps_through_workspace: bool,
}
impl ResolvedPath {
    fn is_inside_workspace(&self, canonical_ws: &Path) -> bool {
        self.steps_through_workspace || self.path.starts_with(canonical_ws)
    }
}

fn push_front_components(pending: &mut VecDeque<OwnedComponent>, path: &Path) {
    for component in path.components().rev() {
        let owned = match component {
            Component::Prefix(prefix) => OwnedComponent::Prefix(prefix.as_os_str().to_os_string()),
            Component::RootDir => OwnedComponent::RootDir,
            Component::CurDir => OwnedComponent::CurDir,
            Component::ParentDir => OwnedComponent::ParentDir,
            Component::Normal(name) => OwnedComponent::Normal(name.to_os_string()),
        };
        pending.push_front(owned);
    }
}

/// Queue the components of `path` anchored to an absolute root without lexically collapsing `..`.
///
/// Unlike [`std::path::absolute`], which calls `GetFullPathNameW` on Windows and collapses
/// `file\..` before component inspection, this keeps every `ParentDir` component intact so
/// [`resolve_path`] inspects non-directory and symlinked components before stepping back up.
fn initial_components(path: &Path) -> Option<VecDeque<OwnedComponent>> {
    if path.as_os_str().is_empty() {
        return None;
    }
    let mut pending = VecDeque::new();
    let mut components = path.components();
    match components.next() {
        Some(Component::Prefix(prefix)) => {
            if path.has_root() {
                push_front_components(&mut pending, path);
            } else if matches!(prefix.kind(), Prefix::Disk(_)) {
                // Drive-relative Windows path (`C:foo\..\bar`): resolve only the drive's current
                // directory (`C:`), then append the remaining path components verbatim.
                let drive_base = path::absolute(Path::new(prefix.as_os_str())).ok()?;
                push_front_components(&mut pending, components.as_path());
                push_front_components(&mut pending, &drive_base);
            } else {
                return None;
            }
        }
        Some(Component::RootDir) => {
            push_front_components(&mut pending, path);
            if !path.is_absolute() {
                // Rooted Windows path without a drive prefix (`\foo\..\bar`): inherit only the
                // current working directory's prefix (e.g. `C:`), preserving `..` in `path`.
                let cwd = std::env::current_dir().ok()?;
                let Some(Component::Prefix(prefix)) = cwd.components().next() else {
                    return None;
                };
                pending.push_front(OwnedComponent::Prefix(prefix.as_os_str().to_os_string()));
            }
        }
        Some(_) => {
            let cwd = std::env::current_dir().ok()?;
            push_front_components(&mut pending, path);
            push_front_components(&mut pending, &cwd);
        }
        None => return None,
    }
    Some(pending)
}

/// Walks the queued components of one path, see [`resolve_path`].
struct PathWalk<'a> {
    workspace_root: Option<&'a Path>,
    pending: VecDeque<OwnedComponent>,
    resolved: PathBuf,
    symlink_hops: usize,
    steps_through_workspace: bool,
}

impl PathWalk<'_> {
    fn enter_root(&mut self) {
        self.resolved.push(Component::RootDir.as_os_str());
        if let Ok(canonical) = canonicalize(&self.resolved) {
            self.resolved = canonical;
        }
    }

    /// Step into the entry `name`, or queue the target of the symlink that has this name.
    fn enter(&mut self, name: &OsStr) -> Option<()> {
        let is_below_workspace = self.workspace_root.is_some_and(|root| {
            !self.resolved.as_os_str().is_empty() && self.resolved.starts_with(root)
        });
        if is_below_workspace {
            self.steps_through_workspace = true;
        }

        let candidate = self.resolved.join(name);
        match fs::read_link(&candidate) {
            Ok(target) => self.follow_symlink(&target),
            Err(error) if error.kind() == ErrorKind::PermissionDenied => None,
            Err(_) => {
                self.resolved = resolve_entry(candidate, !self.pending.is_empty())?;
                Some(())
            }
        }
    }

    fn follow_symlink(&mut self, raw_target: &Path) -> Option<()> {
        if self.symlink_hops >= MAX_SYMLINK_DEPTH || raw_target.as_os_str().is_empty() {
            return None;
        }
        self.symlink_hops = self.symlink_hops.checked_add(1)?;

        let target = shell_path(raw_target);
        match target.components().next() {
            Some(Component::Prefix(_)) if !target.has_root() => return None,
            Some(Component::Prefix(_)) => self.resolved.clear(),
            Some(Component::RootDir) => self.resolved = path_prefix(&self.resolved),
            _ => {}
        }
        push_front_components(&mut self.pending, &target);
        Some(())
    }
}

/// The Windows prefix of `path`, such as `C:`, or an empty path if it has none.
fn path_prefix(path: &Path) -> PathBuf {
    match path.components().next() {
        Some(Component::Prefix(prefix)) => PathBuf::from(prefix.as_os_str()),
        _ => PathBuf::new(),
    }
}

/// Canonicalize `candidate`, which is no readable symlink, or keep it if it does not exist.
///
/// Returns `None` if it cannot be inspected, or if components follow a non-directory.
fn resolve_entry(candidate: PathBuf, has_more_components: bool) -> Option<PathBuf> {
    let metadata = match fs::symlink_metadata(&candidate) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Some(candidate),
        Err(_) => return None,
    };
    if metadata.file_type().is_symlink() || (!metadata.is_dir() && has_more_components) {
        return None;
    }
    canonicalize(&candidate).ok()
}

/// Resolve `path` one component at a time, following every symlink itself up to
/// [`MAX_SYMLINK_DEPTH`] and checking every traversed directory against `workspace_root`.
///
/// Converts relative paths to absolute paths, canonicalizes existing non-symlink components so
/// symlinked ancestors (such as `/tmp -> /private/tmp` on macOS) and case-insensitive filesystems
/// match canonical workspace roots, follows existing and dangling symlinks directly, and lexically
/// normalizes remaining non-existent `.` / `..` components.
///
/// Returns `None` if `path` cannot be absolutized, if a component cannot be inspected (such as
/// permission denied or traversing beneath a non-directory), or if symlink resolution exceeds
/// [`MAX_SYMLINK_DEPTH`] (such as a symlink cycle or an excessively deep chain), so callers fail
/// closed (RFC-0002 CS-34).
fn resolve_path(path: &Path, workspace_root: Option<&Path>) -> Option<ResolvedPath> {
    let mut walk = PathWalk {
        workspace_root,
        pending: initial_components(path)?,
        resolved: PathBuf::new(),
        symlink_hops: 0,
        steps_through_workspace: false,
    };

    while let Some(component) = walk.pending.pop_front() {
        match component {
            OwnedComponent::Prefix(prefix) => walk.resolved = PathBuf::from(prefix),
            OwnedComponent::RootDir => walk.enter_root(),
            OwnedComponent::CurDir => {}
            OwnedComponent::ParentDir => {
                walk.resolved.pop();
            }
            OwnedComponent::Normal(name) => walk.enter(&name)?,
        }
    }
    Some(ResolvedPath {
        path: walk.resolved,
        steps_through_workspace: walk.steps_through_workspace,
    })
}

/// Whether tools that work in `workspace` can write the file at `path`, or put another one there.
///
/// When `allow_home` is `false`, `$HOME` is never exposed as a workspace root (see
/// [`resolve_workspace_policy`]), so files inside `$HOME` are not writable by workspace tools.
/// When `allow_home` is `true`, `$HOME` IS exposed to tools, so containment applies strictly to
/// `$HOME` as well (`R13`/`R19`).
fn is_in_workspace_with_allow_home(path: &Path, workspace: &Path, allow_home: bool) -> bool {
    let Some(workspace) = resolve_path(workspace, None) else {
        return true;
    };
    if !allow_home
        && home_dir()
            .and_then(|home| resolve_path(&home, None))
            .is_some_and(|home| home.path == workspace.path)
    {
        return false;
    }
    resolve_path(path, Some(&workspace.path))
        .is_none_or(|resolved| resolved.is_inside_workspace(&workspace.path))
}

/// Crate-internal helper enforcing that host-private stores (such as `agent.db` or vault keys)
/// never reside inside an exposed workspace, including `$HOME` (`R13`, `R19`).
#[cfg(any(feature = "auth", feature = "secrets", feature = "tool-mcp-bridge"))]
pub(crate) fn path_inside_workspace(path: &Path, workspace: &Path) -> bool {
    is_in_workspace_with_allow_home(path, workspace, true)
}

/// Default config file path (`$XDG_CONFIG_HOME/oms-next/config.toml` or
/// `~/.config/oms-next/config.toml`, on Windows `%APPDATA%\oms-next\config.toml`).
pub(crate) fn default_config_path() -> Option<PathBuf> {
    config_home().map(|dir| dir.join("oms-next").join("config.toml"))
}

/// Default OMS host data directory (`$XDG_DATA_HOME/oms-next` or `~/.local/share/oms-next`, on
/// Windows `%LOCALAPPDATA%\oms-next`).
///
/// Fails if the environment names no such directory. A shared temp directory would let another local user supply
/// the sessions and grants.
pub fn default_data_dir() -> OmsResult<PathBuf> {
    oms_store::default_data_dir("oms-next").map_err(|error| error.to_string())
}

/// Resolve workspace security policy:
/// - Explicit `--data-dir` residing inside workspace ALWAYS fails closed.
/// - Launching bare `oms-next` directly in `$HOME` runs in `UserGlobal` scope with
///   `expose_workspace_root = false` so `$HOME` (containing grants & `~/.oms/agent/`) is never
///   exposed as an unrestricted filesystem root to tools.
/// - A directory around `$HOME`, such as `/home`, is refused for the same reason.
/// - Normal project directories get `ExecutionContextScope::Project` and `expose_workspace_root = true`.
pub fn resolve_workspace_policy(
    workspace: &Path,
    data_dir: &Path,
    explicit_data_dir: bool,
) -> OmsResult<(ExecutionContextScope, bool)> {
    resolve_workspace_policy_with_allow_home(workspace, data_dir, explicit_data_dir, false)
}

/// Like [`resolve_workspace_policy`], with an explicit user-level `allow_home` opt-in (`R13`).
///
/// Even when `allow_home` is `true`, a `data_dir` residing inside `$HOME` (or inside `workspace`)
/// ALWAYS fails closed so tools can never touch `grants.sqlite`, `sessions.sqlite`, or `agent.db`.
pub fn resolve_workspace_policy_with_allow_home(
    workspace: &Path,
    data_dir: &Path,
    explicit_data_dir: bool,
    allow_home: bool,
) -> OmsResult<(ExecutionContextScope, bool)> {
    let canonical_ws = resolve_path(workspace, None)
        .ok_or_else(|| {
            format!(
                "cannot resolve workspace `{}` for containment check (symlink depth limit exceeded or path invalid)",
                workspace.display()
            )
        })?
        .path;
    let resolved_data_dir = resolve_path(data_dir, Some(&canonical_ws)).ok_or_else(|| {
        format!(
            "cannot resolve OMS data directory `{}` for containment check (symlink depth limit exceeded or path invalid)",
            data_dir.display()
        )
    })?;
    let data_inside_ws = resolved_data_dir.is_inside_workspace(&canonical_ws);

    let home = match home_dir() {
        Some(raw_home) => Some(
            resolve_path(&raw_home, Some(&canonical_ws)).ok_or_else(|| {
                format!(
                    "cannot resolve home directory `{}` for containment check (symlink depth limit exceeded or path invalid)",
                    raw_home.display()
                )
            })?,
        ),
        None => None,
    };

    if explicit_data_dir && data_inside_ws {
        return Err(format!(
            "unsafe --data-dir `{}` resides inside workspace `{}`; choose a data directory outside the workspace",
            data_dir.display(),
            workspace.display()
        ));
    }
    if home.as_ref().is_some_and(|home| home.path == canonical_ws) {
        if allow_home && !data_inside_ws {
            return Ok((ExecutionContextScope::UserGlobal, true));
        }
        return Ok((ExecutionContextScope::UserGlobal, false));
    }
    if data_inside_ws {
        return Err(format!(
            "OMS data directory `{}` resides inside workspace `{}`; pass --data-dir outside the workspace or run `oms-next` inside a project directory",
            data_dir.display(),
            workspace.display()
        ));
    }
    if let Some(home) = home.filter(|home| home.is_inside_workspace(&canonical_ws)) {
        return Err(format!(
            "workspace `{}` contains the home directory `{}`, so tools could read OMS credentials; choose a project directory",
            workspace.display(),
            home.path.display()
        ));
    }
    Ok((project_context_scope(&canonical_ws), true))
}
