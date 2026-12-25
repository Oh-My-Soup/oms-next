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

use std::{
    collections::VecDeque,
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

use crate::tool_config::{DebugAdapterConfig, LanguageServerConfig};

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
    /// Optional custom `~/.oms/agent` catalog directory override.
    #[serde(default)]
    pub oms_agent_dir: Option<String>,
    /// Optional path to the `oms-next` source directory used by `oms-next module apply` to rebuild
    /// a tailored lean binary containing only `enabled_modules`.
    #[serde(default)]
    pub source_dir: Option<String>,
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
            oms_agent_dir: None,
            source_dir: None,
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
        if !is_in_workspace(&path, workspace) {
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
fn is_in_workspace(path: &Path, workspace: &Path) -> bool {
    let Some(workspace) = resolve_path(workspace, None) else {
        return true;
    };
    // Tools never get the home directory, see `resolve_workspace_policy`.
    if home_dir()
        .and_then(|home| resolve_path(&home, None))
        .is_some_and(|home| home.path == workspace.path)
    {
        return false;
    }
    resolve_path(path, Some(&workspace.path))
        .is_none_or(|resolved| resolved.is_inside_workspace(&workspace.path))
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

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "oms-next-config-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Creating a symlink on Windows needs a privilege that a test runner can lack.
    #[cfg(unix)]
    #[test]
    fn config_is_saved_through_a_symlinked_config_directory() {
        let dir = temp_dir("linked");
        let real_dir = dir.join("dotfiles");
        let linked_dir = dir.join("oms-next");
        fs::create_dir(&real_dir).unwrap();
        std::os::unix::fs::symlink(&real_dir, &linked_dir).unwrap();

        let config = OmsNextConfig::default();
        config
            .save_to_path(&linked_dir.join("config.toml"))
            .unwrap();

        assert!(linked_dir.is_symlink());
        let saved = OmsNextConfig::load_from_path(&real_dir.join("config.toml")).unwrap();
        assert_eq!(saved, config);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Windows reports a path below a file as missing, and creating a symlink there needs a
    /// privilege.
    #[cfg(unix)]
    #[test]
    fn only_a_missing_config_means_the_defaults() {
        let dir = temp_dir("unreadable");
        let load = |path: &Path| OmsNextConfig::load_from_path(path);
        assert_eq!(load(&dir.join("config.toml")), Ok(OmsNextConfig::default()));

        let file = dir.join("file");
        fs::write(&file, "").unwrap();
        let error = load(&file.join("config.toml")).unwrap_err();
        assert!(error.contains("failed reading config"), "{error}");

        let link = dir.join("link.toml");
        std::os::unix::fs::symlink(dir.join("not-mounted.toml"), &link).unwrap();
        let error = load(&link).unwrap_err();
        assert!(error.contains("failed reading config"), "{error}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn safety_rules_are_read_and_an_unknown_sandbox_is_refused() {
        let dir = temp_dir("rules");
        let path = dir.join("config.toml");
        fs::write(
            &path,
            "denied_tools = [\"ssh\"]\nrestricted_paths = [\"secrets\"]\nshell_sandbox = \"off\"\n",
        )
        .unwrap();
        let config = OmsNextConfig::load_from_path(&path).unwrap();
        assert_eq!(config.denied_tools, ["ssh"]);
        assert_eq!(config.restricted_paths, ["secrets"]);
        assert_eq!(config.shell_sandbox, ShellSandboxChoice::Off);
        assert_eq!(config.missing_shell_sandbox_notice(), None);
        assert_eq!(config.approval_mode, ApprovalModeChoice::Default);

        config.save_to_path(&path).unwrap();
        assert_eq!(OmsNextConfig::load_from_path(&path).unwrap(), config);

        fs::write(&path, "theme = \"dark\"\n").unwrap();
        let old = OmsNextConfig::load_from_path(&path).unwrap();
        assert_eq!(old.shell_sandbox, ShellSandboxChoice::Workspace);
        assert_eq!(
            old.missing_shell_sandbox_notice().is_some(),
            !SHELL_SANDBOX_AVAILABLE
        );

        for unknown in ["shell_sandbox = \"none\"\n", "approval_mode = \"never\"\n"] {
            fs::write(&path, unknown).unwrap();
            assert!(OmsNextConfig::load_from_path(&path).is_err(), "{unknown}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn yolo_from_a_file_in_the_workspace_is_ignored() {
        let dir = temp_dir("project-yolo");
        let workspace = dir.join("workspace");
        fs::create_dir_all(workspace.join("dotfiles")).unwrap();
        // What is left of the mode in the file, and whether the user is told.
        let load = |path: &Path| {
            let mut config = OmsNextConfig::load_from_path(path).unwrap();
            let notice = config.ignore_project_yolo(Some(path), &workspace);
            (config.approval_mode, notice.is_some())
        };

        let inside = workspace.join("dotfiles/config.toml");
        let outside = dir.join("config.toml");
        for path in [&inside, &outside] {
            fs::write(path, "approval_mode = \"yolo\"\n").unwrap();
        }
        assert_eq!(load(&inside), (ApprovalModeChoice::Default, true));
        assert_eq!(load(&outside), (ApprovalModeChoice::Yolo, false));

        // Creating a symlink on Windows needs a privilege that a test runner can lack.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let linked_dir = dir.join("oms-next");
            symlink(workspace.join("dotfiles"), &linked_dir).unwrap();
            let linked_file = dir.join("linked.toml");
            symlink(&inside, &linked_file).unwrap();
            // The agent can replace this link.
            let leads_out = workspace.join("out.toml");
            symlink(&outside, &leads_out).unwrap();
            for path in [linked_dir.join("config.toml"), linked_file, leads_out] {
                let loaded = load(&path);
                let expected = (ApprovalModeChoice::Default, true);
                assert_eq!(loaded, expected, "{}", path.display());
            }
        }

        fs::write(&inside, "approval_mode = \"prompt-all\"\n").unwrap();
        assert_eq!(load(&inside), (ApprovalModeChoice::PromptAll, false));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn choices_are_saved_as_the_text_that_selects_them() {
        for choice in [
            ApprovalModeChoice::Default,
            ApprovalModeChoice::PromptAll,
            ApprovalModeChoice::Yolo,
        ] {
            assert_eq!(ApprovalModeChoice::parse(choice.as_str()), Some(choice));
            let config = OmsNextConfig {
                approval_mode: choice,
                ..OmsNextConfig::default()
            };
            let text = toml::to_string(&config).unwrap();
            let line = format!("approval_mode = \"{}\"\n", choice.as_str());
            assert!(text.contains(&line), "{text}");
            assert_eq!(toml::from_str::<OmsNextConfig>(&text), Ok(config));
        }
        for text in ["standard", "safe", "full", "none", "files,board"] {
            assert_eq!(ToolPackPreset::parse(text).to_config_text(), text);
        }
    }

    #[test]
    fn nonexistent_data_dir_inside_workspace_is_refused_through_relative_and_symlinked_paths() {
        let cwd = std::env::current_dir().unwrap();
        let relative_inside = Path::new("./oms-next-nonexistent-relative-data");
        assert!(
            resolve_workspace_policy(&cwd, relative_inside, true).is_err(),
            "relative non-existent --data-dir inside cwd must fail closed"
        );
        // Positive control: a sibling reached through `..` stays outside the workspace.
        let canonical_cwd = canonicalize(&cwd).unwrap_or_else(|_| cwd.clone());
        let is_home_or_contains_home = home_dir()
            .map(|home| canonicalize(&home).unwrap_or(home))
            .is_some_and(|home| home.starts_with(&canonical_cwd));
        if !is_home_or_contains_home {
            let relative_outside = Path::new("../oms-next-nonexistent-outside-data");
            assert!(
                resolve_workspace_policy(&cwd, relative_outside, true).is_ok(),
                "sibling non-existent --data-dir via `..` must be allowed"
            );
        }

        let dir = temp_dir("containment");
        let real_root = dir.join("real");
        let real_ws = real_root.join("proj");
        fs::create_dir_all(&real_ws).unwrap();

        // Missing sibling followed by `..` collapsing back into the workspace.
        let collapsed_inside = real_root.join("missing/../proj/new-data");
        assert!(
            resolve_workspace_policy(&real_ws, &collapsed_inside, true).is_err(),
            "non-existent path collapsing via `..` into workspace must fail closed"
        );
        let outside_via_parent = real_ws.join("../outside-data");
        assert!(
            resolve_workspace_policy(&real_ws, &outside_via_parent, true).is_ok(),
            "outside path reached via `..` from workspace must be allowed"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            // Symlinked ancestor (like macOS `/tmp -> /private/tmp`).
            let link_root = dir.join("link");
            symlink(&real_root, &link_root).unwrap();
            let ws_via_link = link_root.join("proj");
            let data_via_link = ws_via_link.join("new-data");
            assert!(
                resolve_workspace_policy(&ws_via_link, &data_via_link, true).is_err(),
                "non-existent data_dir under symlinked workspace ancestor must fail closed"
            );
            assert!(
                resolve_workspace_policy(&real_ws, &data_via_link, false).is_err(),
                "implicit non-existent data_dir under symlinked workspace ancestor must fail closed"
            );
            let outside_via_link = link_root.join("outside-data");
            assert!(
                resolve_workspace_policy(&ws_via_link, &outside_via_link, true).is_ok(),
                "non-existent data_dir outside symlinked workspace must be allowed"
            );

            // Dangling symlink outside workspace pointing into workspace.
            let dangling_into_ws = dir.join("dangling-into-ws");
            symlink(real_ws.join("future-data"), &dangling_into_ws).unwrap();
            assert!(
                resolve_workspace_policy(&real_ws, &dangling_into_ws, true).is_err(),
                "dangling symlink pointing inside workspace must fail closed"
            );

            // Symlink inside workspace pointing outside workspace.
            let outside_dir = dir.join("outside");
            fs::create_dir_all(&outside_dir).unwrap();
            let link_out = real_ws.join("link-out");
            symlink(&outside_dir, &link_out).unwrap();
            assert!(
                resolve_workspace_policy(&real_ws, &link_out.join("new-data"), true).is_err(),
                "data_dir traversing a symlink inside workspace must fail closed"
            );

            // Symlink outside workspace pointing to a subdirectory inside workspace, followed by `..`.
            let ws_sub = real_ws.join("sub");
            fs::create_dir_all(&ws_sub).unwrap();
            let link_in = outside_dir.join("link-in");
            symlink(&ws_sub, &link_in).unwrap();
            assert!(
                resolve_workspace_policy(&real_ws, &link_in.join("../new-data"), true).is_err(),
                "symlink into workspace followed by `..` must resolve to workspace and fail closed"
            );
        }

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn yolo_from_a_nested_symlink_inside_the_workspace_is_ignored() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("nested-yolo");
        let workspace = dir.join("workspace");
        let outside_sub = dir.join("outside/sub");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&outside_sub).unwrap();
        let outside_cfg = outside_sub.join("config.toml");
        fs::write(&outside_cfg, "approval_mode = \"yolo\"\n").unwrap();

        let linked_dir = workspace.join("linked");
        symlink(dir.join("outside"), &linked_dir).unwrap();
        let nested_via_workspace = linked_dir.join("sub/config.toml");

        let load = |path: &Path| {
            let mut config = OmsNextConfig::load_from_path(path).unwrap();
            let notice = config.ignore_project_yolo(Some(path), &workspace);
            (config.approval_mode, notice.is_some())
        };

        // Positive control: the same file loaded directly outside the workspace keeps yolo.
        assert_eq!(load(&outside_cfg), (ApprovalModeChoice::Yolo, false));
        assert_eq!(
            load(&workspace.join("../outside/sub/config.toml")),
            (ApprovalModeChoice::Yolo, false)
        );
        // Through a nested symlink inside the workspace, the agent can swap `linked`.
        assert_eq!(
            load(&nested_via_workspace),
            (ApprovalModeChoice::Default, true)
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn deep_and_cyclic_symlink_chains_resolve_past_ntfs_limit_and_fail_closed_when_exhausted() {
        use std::os::unix::fs::symlink;

        let dir = canonicalize(&temp_dir("symlink-depth")).unwrap();
        let workspace = dir.join("workspace");
        let outside = dir.join("outside");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let make_chain = |prefix: &str, hops: usize, target: PathBuf| -> PathBuf {
            let mut current = target;
            for step in 0..hops {
                let link = dir.join(format!("{prefix}-{step}"));
                symlink(&current, &link).unwrap();
                current = link;
            }
            current
        };

        let check_yolo = |cfg_path: &Path, ws_path: &Path| {
            let mut config = OmsNextConfig {
                approval_mode: ApprovalModeChoice::Yolo,
                ..OmsNextConfig::default()
            };
            let notice = config.ignore_project_yolo(Some(cfg_path), ws_path);
            (config.approval_mode, notice.is_some())
        };

        // 45-hop and 63-hop chains (above Linux MAXSYMLINKS=40, up to NTFS MAX_REPARSE_POINTS=63)
        // must still resolve accurately instead of failing open.
        for (label, hops) in [("forty-five", 45), ("ntfs-max", 63)] {
            let chain_into_ws =
                make_chain(&format!("{label}-in"), hops, workspace.join("future-data"));
            assert!(
                resolve_workspace_policy(&workspace, &chain_into_ws, true).is_err(),
                "{hops}-hop symlink chain into workspace must fail closed for --data-dir"
            );
            assert_eq!(
                check_yolo(&chain_into_ws, &workspace),
                (ApprovalModeChoice::Default, true),
                "{hops}-hop symlink chain into workspace must ignore project yolo"
            );

            let chain_outside_ws =
                make_chain(&format!("{label}-out"), hops, outside.join("future-data"));
            assert!(
                resolve_workspace_policy(&workspace, &chain_outside_ws, true).is_ok(),
                "{hops}-hop symlink chain outside workspace must be allowed"
            );
            assert_eq!(
                check_yolo(&chain_outside_ws, &workspace),
                (ApprovalModeChoice::Yolo, false),
                "{hops}-hop symlink chain outside workspace must preserve yolo"
            );
        }

        // Exceeding MAX_SYMLINK_DEPTH (both pointing outside and inside) must fail closed.
        let exhausted_hops = MAX_SYMLINK_DEPTH + 1;
        let exhausted_outside =
            make_chain("exhausted-out", exhausted_hops, outside.join("future-data"));
        assert!(resolve_path(&exhausted_outside, None).is_none());
        assert!(
            resolve_workspace_policy(&workspace, &exhausted_outside, true).is_err(),
            "depth-exhausted explicit --data-dir must fail closed"
        );
        assert!(
            resolve_workspace_policy(&workspace, &exhausted_outside, false).is_err(),
            "depth-exhausted implicit data_dir must fail closed"
        );
        assert!(
            resolve_workspace_policy(&exhausted_outside, &outside, true).is_err(),
            "depth-exhausted workspace must fail closed"
        );
        assert_eq!(
            check_yolo(&exhausted_outside, &workspace),
            (ApprovalModeChoice::Default, true),
            "depth-exhausted config path must fail closed and ignore yolo"
        );
        assert_eq!(
            check_yolo(&outside.join("config.toml"), &exhausted_outside),
            (ApprovalModeChoice::Default, true),
            "depth-exhausted workspace path must fail closed and ignore yolo"
        );

        // Symlink cycle must fail closed everywhere.
        let cycle_alpha = dir.join("cycle-alpha");
        let cycle_beta = dir.join("cycle-beta");
        symlink(&cycle_beta, &cycle_alpha).unwrap();
        symlink(&cycle_alpha, &cycle_beta).unwrap();
        assert!(resolve_path(&cycle_alpha, None).is_none());
        assert!(resolve_workspace_policy(&workspace, &cycle_alpha, true).is_err());
        assert!(resolve_workspace_policy(&cycle_alpha, &outside, true).is_err());
        assert_eq!(
            check_yolo(&cycle_alpha, &workspace),
            (ApprovalModeChoice::Default, true)
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn symlink_targets_stepping_through_workspace_links_are_treated_as_inside_workspace() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("symlink-target-ws");
        let workspace = dir.join("dotfiles");
        let outside = dir.join("outside");
        let other_dotfiles = dir.join("dotfiles-outside");
        let config_dir = dir.join(".config/oms-next");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(outside.join("data")).unwrap();
        fs::create_dir_all(&other_dotfiles).unwrap();
        fs::create_dir_all(&config_dir).unwrap();

        let outside_cfg = outside.join("config.toml");
        fs::write(&outside_cfg, "approval_mode = \"yolo\"\n").unwrap();

        // `result` lives inside the workspace and leads back outside it; the agent can swap it.
        symlink(&outside, workspace.join("result")).unwrap();
        // Indirect symlink outside the workspace pointing to the workspace itself.
        let indirect_ws = dir.join("indirect-dotfiles");
        symlink(&workspace, &indirect_ws).unwrap();

        // Direct, relative, and indirect symlinks outside the workspace whose targets traverse
        // `dotfiles/result` inside the workspace.
        let linked_config = config_dir.join("config.toml");
        symlink(workspace.join("result/config.toml"), &linked_config).unwrap();
        let relative_config = config_dir.join("relative.toml");
        symlink("../../dotfiles/result/config.toml", &relative_config).unwrap();
        let indirect_config = config_dir.join("indirect.toml");
        symlink(indirect_ws.join("result/config.toml"), &indirect_config).unwrap();

        let load_yolo = |path: &Path| {
            let mut config = OmsNextConfig::load_from_path(path).unwrap();
            let notice = config.ignore_project_yolo(Some(path), &workspace);
            (config.approval_mode, notice.is_some())
        };

        for path in [&linked_config, &relative_config, &indirect_config] {
            assert_eq!(
                load_yolo(path),
                (ApprovalModeChoice::Default, true),
                "yolo config reached via workspace symlink target must be refused: {}",
                path.display()
            );
        }

        // `--data-dir` (existing and non-existent) through the same symlink chain must also fail
        // closed.
        let linked_existing_data = dir.join("linked-existing-data");
        symlink(workspace.join("result/data"), &linked_existing_data).unwrap();
        let linked_future_data = dir.join("linked-future-data");
        symlink(workspace.join("result/future-data"), &linked_future_data).unwrap();
        let indirect_data = dir.join("indirect-data");
        symlink(indirect_ws.join("result/future-data"), &indirect_data).unwrap();

        for data_path in [&linked_existing_data, &linked_future_data, &indirect_data] {
            assert!(
                resolve_workspace_policy(&workspace, data_path, true).is_err(),
                "explicit --data-dir traversing workspace symlink target must fail closed: {}",
                data_path.display()
            );
            assert!(
                resolve_workspace_policy(&workspace, data_path, false).is_err(),
                "implicit data_dir traversing workspace symlink target must fail closed: {}",
                data_path.display()
            );
        }

        // Positive controls: legitimate multi-hop symlinks completely outside the workspace
        // (including a sibling whose name shares a string prefix with the workspace) remain
        // allowed for both config and `--data-dir`.
        symlink(&outside, other_dotfiles.join("result")).unwrap();
        let outside_linked_config = config_dir.join("outside.toml");
        symlink(
            other_dotfiles.join("result/config.toml"),
            &outside_linked_config,
        )
        .unwrap();
        assert_eq!(
            load_yolo(&outside_linked_config),
            (ApprovalModeChoice::Yolo, false),
            "legitimate symlink chain completely outside workspace must preserve yolo"
        );

        let outside_linked_data = dir.join("outside-linked-data");
        symlink(
            other_dotfiles.join("result/future-data"),
            &outside_linked_data,
        )
        .unwrap();
        assert!(
            resolve_workspace_policy(&workspace, &outside_linked_data, true).is_ok(),
            "legitimate symlinked --data-dir completely outside workspace must be allowed"
        );
        assert!(
            resolve_workspace_policy(&workspace, &outside_linked_data, false).is_ok(),
            "legitimate implicit symlinked data_dir completely outside workspace must be allowed"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unreadable_or_non_directory_path_components_fail_closed_for_containment() {
        let dir = temp_dir("unreadable-containment");
        let workspace = dir.join("workspace");
        let outside = dir.join("outside");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let regular_file = outside.join("file");
        fs::write(&regular_file, "").unwrap();
        let beneath_file = regular_file.join("config.toml");
        let parent_of_file = regular_file.join("..");
        let parent_of_file_child = regular_file.join("../outside-data");
        let dot_parent_of_file_child = regular_file.join("./../outside-data");

        for invalid in [
            Path::new(""),
            &beneath_file,
            &parent_of_file,
            &parent_of_file_child,
            &dot_parent_of_file_child,
        ] {
            assert!(
                resolve_path(invalid, None).is_none(),
                "empty path or path traversing through a regular file must fail closed: {}",
                invalid.display()
            );
            assert!(
                resolve_workspace_policy(&workspace, invalid, true).is_err(),
                "invalid --data-dir must fail closed: {}",
                invalid.display()
            );
            let mut config = OmsNextConfig {
                approval_mode: ApprovalModeChoice::Yolo,
                ..OmsNextConfig::default()
            };
            assert!(
                config
                    .ignore_project_yolo(Some(invalid), &workspace)
                    .is_some()
            );
            assert_eq!(config.approval_mode, ApprovalModeChoice::Default);
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let locked = outside.join("locked");
            fs::create_dir_all(&locked).unwrap();
            let locked_child = locked.join("config.toml");
            fs::write(&locked_child, "approval_mode = \"yolo\"\n").unwrap();
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

            // Skip only when running with privileges (such as root) that bypass mode bits.
            if fs::symlink_metadata(&locked_child).is_err() {
                assert!(resolve_path(&locked_child, None).is_none());
                assert!(resolve_workspace_policy(&workspace, &locked_child, true).is_err());
                let mut config = OmsNextConfig {
                    approval_mode: ApprovalModeChoice::Yolo,
                    ..OmsNextConfig::default()
                };
                assert!(
                    config
                        .ignore_project_yolo(Some(&locked_child), &workspace)
                        .is_some()
                );
                assert_eq!(config.approval_mode, ApprovalModeChoice::Default);
            }

            fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        }

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_drive_relative_and_rooted_paths_preserve_parent_components_for_containment() {
        use std::path::Component;

        // Anchor against `Cargo.toml` in the current working directory so both `\...` and
        // `X:...` resolve against the active drive without mutating process-global `current_dir`
        // (even when `temp_dir()` lives on a different drive, e.g. `C:` vs `D:` on CI runners).
        let cwd = std::env::current_dir().unwrap();
        let regular_file = cwd.join("Cargo.toml");
        assert!(
            regular_file.is_file(),
            "expected Cargo.toml regular file in {}",
            cwd.display()
        );
        let outside_ws = temp_dir("windows-drive-rooted-containment");
        fs::create_dir_all(&outside_ws).unwrap();

        let mut comps = regular_file.components();
        let Some(Component::Prefix(prefix)) = comps.next() else {
            panic!(
                "expected Windows drive prefix on {}",
                regular_file.display()
            );
        };
        let drive = prefix.as_os_str().to_string_lossy().into_owned();
        let rooted_file = comps.as_path().to_path_buf();
        assert!(rooted_file.has_root() && !rooted_file.is_absolute());

        // 1. Rooted path without drive (`\...\Cargo.toml\..\data` vs valid `\...\data`).
        let rooted_invalid = rooted_file.join("..").join("oms-next-rooted-data");
        assert!(
            resolve_path(&rooted_invalid, None).is_none(),
            "rooted path traversing a regular file then .. must fail closed: {}",
            rooted_invalid.display()
        );
        assert!(resolve_workspace_policy(&outside_ws, &rooted_invalid, true).is_err());

        let rooted_valid = rooted_file
            .parent()
            .unwrap()
            .join("oms-next-rooted-nonexistent-data");
        assert!(
            resolve_path(&rooted_valid, None).is_some(),
            "valid rooted path should resolve: {}",
            rooted_valid.display()
        );
        assert!(resolve_workspace_policy(&cwd, &rooted_valid, true).is_err());
        assert!(resolve_workspace_policy(&outside_ws, &rooted_valid, true).is_ok());

        // 2. Drive-relative path (`X:Cargo.toml\..\data` vs valid `X:data`).
        let drive_rel_invalid = PathBuf::from(format!("{drive}Cargo.toml\\..\\oms-next-rel-data"));
        assert!(
            resolve_path(&drive_rel_invalid, None).is_none(),
            "drive-relative path traversing a regular file then .. must fail closed: {}",
            drive_rel_invalid.display()
        );
        assert!(resolve_workspace_policy(&outside_ws, &drive_rel_invalid, true).is_err());

        let drive_rel_valid = PathBuf::from(format!("{drive}oms-next-drive-rel-nonexistent-data"));
        assert!(
            resolve_path(&drive_rel_valid, None).is_some(),
            "valid drive-relative path should resolve: {}",
            drive_rel_valid.display()
        );
        assert!(resolve_workspace_policy(&cwd, &drive_rel_valid, true).is_err());
        assert!(resolve_workspace_policy(&outside_ws, &drive_rel_valid, true).is_ok());

        fs::remove_dir_all(&outside_ws).unwrap();
    }
}
