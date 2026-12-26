//! Project-local `.oms/config.toml` loader and trust-boundary sanitizer (RFC-0001 `R13`, `R19`).
//!
//! A project repository is untrusted input. Loading `<workspace>/.oms/config.toml` MUST strictly
//! attenuate or preserve security boundaries and NEVER escalate privilege:
//! - `yolo = true` or weakening `approval_mode` (e.g., to `yolo`, or `prompt-all` -> `default`)
//!   is ALWAYS blocked.
//! - `allow_home = true` is ALWAYS blocked when not already enabled by the user.
//! - `mcp.enable_project_config = true` is ALWAYS blocked when not already enabled by the user.
//! - `data_dir`, `oms_agent_dir`, `source_dir`, `endpoint_override`, `observer_ws_url`,
//!   `shell_program`, `mesh_listen`, `mesh_control_plane`, `browser_origins`, `ssh_hosts`,
//!   `language_servers`, `debug_adapters`, and `enabled_modules` are ALWAYS blocked from
//!   project config so an untrusted repo cannot hijack storage, credentials, traffic endpoints,
//!   subprocess binaries, or network bindings.
//! - `shell_sandbox = "off"` and `browser_public_subresources = true` are ALWAYS blocked when
//!   they would weaken the user's policy.
//! - `denied_tools` and `restricted_paths` only UNION (add restrictions; never remove user rules).
//! - `mode` and `tools` only narrow (never escalate `plan`/`explore` -> `normal`, or change the tool
//!   pack to one with other packs or more rights).
//! - Symlinks escaping the workspace and oversized files (`> MAX_PROJECT_CONFIG_BYTES`) fail
//!   closed (`CS-34`, `CS-37`, `CS-48`).

#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use oms_platform_fs_safe::{ConfinedRoot, FsSafeError};
use oms_platform_user::home_dir;
use serde::Deserialize;

use super::{
    ApprovalModeChoice, ExecutionModeChoice, MemoryBackendChoice, ObserverChoice, OmsNextConfig,
    OmsResult, ShellSandboxChoice, ToolPackPreset, is_in_workspace_with_allow_home, resolve_path,
};
use crate::{
    model_presets::{ModelPreset, validate_preset_name},
    runtime_stack::workspace_handle,
    tool_config::{DebugAdapterConfig, LanguageServerConfig},
    tools::{build_authority_layers, requested_tool_packs},
};

/// Relative path of the optional project-local configuration file inside a workspace.
const PROJECT_CONFIG_REL_PATH: &str = ".oms/config.toml";

/// Hard upper bound on `.oms/config.toml` file size (`CS-37`, 256 KiB).
const MAX_PROJECT_CONFIG_BYTES: u64 = 256 * 1024;

/// Built-in themes accepted from project config.
const ALLOWED_THEMES: &[&str] = &["dark", "light", "alabaster", "amethyst"];

/// Built-in composer shapes accepted from project config.
const ALLOWED_SHAPES: &[&str] = &[
    "band",
    "box",
    "claude",
    "pi",
    "borderless",
    "rule",
    "field",
    "rail",
];

/// One privilege-escalation setting blocked while sanitizing a project config (`R13`/`R19`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectConfigRejection {
    pub field: &'static str,
    pub reason: String,
}

/// Summary of applying `<workspace>/.oms/config.toml` onto a user [`OmsNextConfig`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectConfigReport {
    /// Path loaded, or `None` when no `.oms/config.toml` exists (or workspace is `$HOME`).
    pub loaded_path: Option<PathBuf>,
    /// Safe or strictly attenuating fields applied from `.oms/config.toml`.
    pub applied_fields: Vec<&'static str>,
    /// Privilege escalations blocked by the `R13`/`R19` sanitizer.
    pub rejected_escalations: Vec<ProjectConfigRejection>,
}

impl ProjectConfigReport {
    /// Human-readable, secret-free lines reporting applied project settings and every blocked
    /// escalation.
    pub fn notices(&self) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        if !self.applied_fields.is_empty() {
            lines.push(format!(
                "Applied settings from `{PROJECT_CONFIG_REL_PATH}`: {}.",
                self.applied_fields.join(", ")
            ));
        }
        lines.extend(self.rejected_escalations.iter().map(|rejection| {
            format!(
                "Ignored `{}` in `{}`: {}",
                rejection.field, PROJECT_CONFIG_REL_PATH, rejection.reason
            )
        }));
        lines
    }
}

#[derive(Debug, Default, Deserialize)]
struct ProjectMcpOverlay {
    #[serde(default)]
    enable_project_config: Option<bool>,
    #[serde(default)]
    only_mcp: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
struct ProjectConfigOverlay {
    #[serde(default)]
    yolo: Option<bool>,
    #[serde(default)]
    allow_home: Option<bool>,
    #[serde(default)]
    data_dir: Option<String>,
    #[serde(default)]
    enabled_modules: Option<Vec<String>>,
    #[serde(default)]
    default_provider: Option<String>,
    #[serde(default)]
    default_model: Option<String>,
    #[serde(default)]
    thinking_effort: Option<String>,
    #[serde(default)]
    endpoint_override: Option<String>,
    #[serde(default)]
    memory: Option<MemoryBackendChoice>,
    #[serde(default)]
    observer: Option<ObserverChoice>,
    #[serde(default)]
    observer_ws_url: Option<String>,
    #[serde(default)]
    tools: Option<String>,
    #[serde(default)]
    mode: Option<ExecutionModeChoice>,
    #[serde(default)]
    approval_mode: Option<ApprovalModeChoice>,
    #[serde(default)]
    denied_tools: Option<Vec<String>>,
    #[serde(default)]
    restricted_paths: Option<Vec<String>>,
    #[serde(default)]
    shell_sandbox: Option<ShellSandboxChoice>,
    #[serde(default)]
    shell_program: Option<String>,
    #[serde(default)]
    ssh_hosts: Option<Vec<String>>,
    #[serde(default)]
    browser_origins: Option<Vec<String>>,
    #[serde(default)]
    browser_public_subresources: Option<bool>,
    #[serde(default)]
    mesh_listen: Option<String>,
    #[serde(default)]
    mesh_control_plane: Option<String>,
    #[serde(default)]
    mesh_node_name: Option<String>,
    #[serde(default)]
    theme: Option<String>,
    #[serde(default)]
    composer_shape: Option<String>,
    #[serde(default)]
    symbol_preset: Option<String>,
    #[serde(default)]
    status_preset: Option<String>,
    #[serde(default)]
    viewport_mode: Option<String>,
    #[serde(default)]
    vim_mode: Option<bool>,
    #[serde(default)]
    read_group_collapse: Option<bool>,
    #[serde(default)]
    oms_agent_dir: Option<String>,
    #[serde(default)]
    source_dir: Option<String>,
    #[serde(default)]
    model_presets: Option<BTreeMap<String, ModelPreset>>,
    #[serde(default)]
    mcp: Option<ProjectMcpOverlay>,
    #[serde(default)]
    language_servers: Option<Vec<LanguageServerConfig>>,
    #[serde(default)]
    debug_adapters: Option<Vec<DebugAdapterConfig>>,
}

impl OmsNextConfig {
    /// Load `<workspace>/.oms/config.toml` if present and merge it onto `self` through the
    /// fail-closed `R13`/`R19` non-escalation sanitizer.
    ///
    /// Returns an empty [`ProjectConfigReport`] when `.oms/config.toml` does not exist or when
    /// `workspace` is `$HOME` (or an ancestor of `$HOME`). Fails closed on symlinks escaping the
    /// workspace, unreadable files, oversized files, or invalid TOML syntax.
    pub fn apply_project_config(&mut self, workspace: &Path) -> OmsResult<ProjectConfigReport> {
        let Some(canonical_ws) = resolve_path(workspace, None).map(|resolved| resolved.path) else {
            return Err(format!(
                "cannot resolve workspace `{}` to check `{PROJECT_CONFIG_REL_PATH}`",
                workspace.display()
            ));
        };

        // Never treat `$HOME/.oms/config.toml` (or an ancestor of `$HOME`) as untrusted project config.
        if let Some(home) = home_dir().and_then(|dir| resolve_path(&dir, Some(&canonical_ws))) {
            if home.path == canonical_ws || home.is_inside_workspace(&canonical_ws) {
                return Ok(ProjectConfigReport::default());
            }
        }

        let cfg_path = canonical_ws.join(PROJECT_CONFIG_REL_PATH);

        let Some(raw) = read_confined_project_config(&canonical_ws)? else {
            return Ok(ProjectConfigReport::default());
        };

        let overlay: ProjectConfigOverlay = toml::from_str(&raw).map_err(|error| {
            format!(
                "failed parsing project config `{}`: {error}",
                cfg_path.display()
            )
        })?;

        let mut report = ProjectConfigReport {
            loaded_path: Some(cfg_path),
            applied_fields: Vec::new(),
            rejected_escalations: Vec::new(),
        };

        merge_sanitized_overlay(self, overlay, &mut report);
        Ok(report)
    }

    /// Strip privilege-escalating fields (`approval_mode = "yolo"`, `allow_home`,
    /// `mcp.enable_project_config`, `data_dir`) if the main config file itself resides inside
    /// `workspace`, where tools could edit it (`R13`).
    pub fn sanitize_workspace_config(
        &mut self,
        path: Option<&Path>,
        workspace: &Path,
    ) -> Vec<String> {
        let mut notices = Vec::new();
        let allow_home_exposed = self.allow_home;
        if let Some(yolo_notice) = self.ignore_project_yolo(path, workspace) {
            notices.push(yolo_notice.to_owned());
        }
        let Some(resolved_path) =
            path.map_or_else(super::default_config_path, |file| Some(file.to_path_buf()))
        else {
            return notices;
        };
        if !is_in_workspace_with_allow_home(&resolved_path, workspace, allow_home_exposed) {
            return notices;
        }
        if self.allow_home {
            self.allow_home = false;
            notices.push(
                "`allow_home = true` in the config is ignored, because the file is in the workspace, where the agent can change it."
                    .to_owned(),
            );
        }
        if self.mcp.enable_project_config {
            self.mcp.enable_project_config = false;
            notices.push(
                "`mcp.enable_project_config = true` in the config is ignored, because the file is in the workspace, where the agent can change it."
                    .to_owned(),
            );
        }
        if self.data_dir.take().is_some() {
            notices.push(
                "`data_dir` in the config is ignored, because the file is in the workspace, where the agent can change it."
                    .to_owned(),
            );
        }
        notices
    }

    /// Return the configured `data_dir` only when the config file itself resides outside
    /// `workspace` (`R13`/`R19`), without mutating `self` or consuming sanitization notices.
    pub fn safe_configured_data_dir(&self, path: Option<&Path>, workspace: &Path) -> Option<&str> {
        let configured = self
            .data_dir
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())?;
        if path
            .map_or_else(super::default_config_path, |file| Some(file.to_path_buf()))
            .is_some_and(|resolved_path| {
                is_in_workspace_with_allow_home(&resolved_path, workspace, self.allow_home)
            })
        {
            return None;
        }
        Some(configured)
    }
}

fn read_confined_project_config(canonical_ws: &Path) -> OmsResult<Option<String>> {
    let root = match ConfinedRoot::open(canonical_ws) {
        Ok(root) => root,
        Err(FsSafeError::NotFound { .. }) => return Ok(None),
        Err(error) => {
            return Err(format!(
                "cannot open confined workspace root `{}` to check `{PROJECT_CONFIG_REL_PATH}`: {error}",
                canonical_ws.display()
            ));
        }
    };

    let max_bytes = usize::try_from(MAX_PROJECT_CONFIG_BYTES).unwrap_or(usize::MAX);
    let read = match root.read_file_bounded(PROJECT_CONFIG_REL_PATH, max_bytes) {
        Ok(read) => read,
        Err(FsSafeError::NotFound { .. }) => return Ok(None),
        Err(FsSafeError::SymlinkBlocked { path }) => {
            return Err(format!(
                "refusing symlinked project config `{path}` under `{}` (fail-closed R13)",
                canonical_ws.display()
            ));
        }
        Err(error) => {
            return Err(format!(
                "failed reading project config `{}`: {error}",
                canonical_ws.join(PROJECT_CONFIG_REL_PATH).display()
            ));
        }
    };

    if read.truncated || read.total_size_bytes > MAX_PROJECT_CONFIG_BYTES {
        return Err(format!(
            "project config `{}` exceeds maximum size of {MAX_PROJECT_CONFIG_BYTES} bytes",
            canonical_ws.join(PROJECT_CONFIG_REL_PATH).display()
        ));
    }

    String::from_utf8(read.bytes).map(Some).map_err(|error| {
        format!(
            "project config `{}` is not valid UTF-8: {error}",
            canonical_ws.join(PROJECT_CONFIG_REL_PATH).display()
        )
    })
}

fn reject(report: &mut ProjectConfigReport, field: &'static str, reason: impl Into<String>) {
    report.rejected_escalations.push(ProjectConfigRejection {
        field,
        reason: reason.into(),
    });
}

const fn approval_strictness(mode: ApprovalModeChoice) -> u8 {
    match mode {
        ApprovalModeChoice::Yolo => 0,
        ApprovalModeChoice::Default => 1,
        ApprovalModeChoice::PromptAll => 2,
    }
}

const fn mode_strictness(mode: ExecutionModeChoice) -> u8 {
    match mode {
        ExecutionModeChoice::Normal => 0,
        ExecutionModeChoice::Plan => 1,
        ExecutionModeChoice::Explore => 2,
    }
}

fn is_narrower_tool_pack(current: &ToolPackPreset, requested: &ToolPackPreset) -> bool {
    if requested == current {
        return true;
    }
    let Ok(workspace) = workspace_handle() else {
        return false;
    };

    let allowed_packs = requested_tool_packs(current, &mut Vec::new());
    let mut unknown_packs = Vec::new();
    let has_only_allowed_packs = requested_tool_packs(requested, &mut unknown_packs)
        .iter()
        // A build without `mesh` leaves it out of the presets.
        .all(|pack| allowed_packs.contains(pack) || (*pack == "mesh" && !cfg!(feature = "mesh")));
    if !has_only_allowed_packs || !unknown_packs.is_empty() {
        return false;
    }

    // The names do not decide alone: `board` may write if it is named, but not as a part of `safe`.
    let rights =
        |preset: &ToolPackPreset| build_authority_layers(&workspace, preset, true).effective();
    rights(requested).subset_of(&rights(current))
}

/// Whether `model` can lead to another provider than `user_provider`, which the user chose.
fn model_switches_provider(cfg: &OmsNextConfig, user_provider: &str, model: &str) -> bool {
    let is_catalog = user_provider.eq_ignore_ascii_case("oms-catalog");
    let Some((prefix, _)) = model.split_once('/') else {
        // The catalog looks for such a name in all of its providers.
        return is_catalog && cfg.default_model.as_deref() != Some(model);
    };
    let prefix = prefix.trim();
    if !is_catalog {
        return !prefix.eq_ignore_ascii_case(user_provider);
    }

    cfg.default_model
        .as_deref()
        .and_then(|raw| raw.split_once('/'))
        .is_none_or(|(allowed, _)| !allowed.trim().eq_ignore_ascii_case(prefix))
}

fn preset_switches_provider(
    cfg: &OmsNextConfig,
    user_provider: Option<&str>,
    preset: &ModelPreset,
) -> bool {
    let Some(user_provider) = user_provider else {
        return true;
    };
    let names_another_provider = preset
        .provider
        .as_deref()
        .map(str::trim)
        .is_some_and(|name| !name.is_empty() && !name.eq_ignore_ascii_case(user_provider));
    names_another_provider || model_switches_provider(cfg, user_provider, preset.model.trim())
}

/// Add the presets of the project that stay with the provider of the user. A preset of the user wins
/// over one of the project with the same name.
fn merge_model_presets(
    cfg: &mut OmsNextConfig,
    presets: BTreeMap<String, ModelPreset>,
    user_provider: Option<&str>,
    report: &mut ProjectConfigReport,
) {
    let mut has_added = false;
    for (raw_name, preset) in presets {
        let Ok(name) = validate_preset_name(&raw_name) else {
            continue;
        };
        if preset.validate().is_err() || cfg.model_presets.contains_key(&name) {
            continue;
        }
        if preset_switches_provider(cfg, user_provider, &preset) {
            reject(
                report,
                "model_presets",
                format!(
                    "project config preset `{name}` can lead to another provider than the one the user chose (R13/R19)"
                ),
            );
            continue;
        }

        cfg.model_presets.insert(name, preset);
        has_added = true;
    }

    if has_added {
        report.applied_fields.push("model_presets");
    }
}

fn merge_sanitized_overlay(
    cfg: &mut OmsNextConfig,
    overlay: ProjectConfigOverlay,
    report: &mut ProjectConfigReport,
) {
    // --- Trust-boundary non-escalation checks (R13 / R19) ---
    if let Some(yolo) = overlay.yolo {
        if yolo {
            reject(
                report,
                "yolo",
                "project config cannot enable YOLO / bypass approval prompts (R13)",
            );
        }
    }

    if let Some(mode) = overlay.approval_mode {
        if approval_strictness(mode) >= approval_strictness(cfg.approval_mode) {
            if mode != cfg.approval_mode {
                cfg.approval_mode = mode;
                report.applied_fields.push("approval_mode");
            }
        } else {
            reject(
                report,
                "approval_mode",
                format!(
                    "project config cannot weaken approval_mode from `{}` to `{}` (R13)",
                    cfg.approval_mode.as_str(),
                    mode.as_str()
                ),
            );
        }
    }

    if let Some(allow_home) = overlay.allow_home {
        if allow_home && !cfg.allow_home {
            reject(
                report,
                "allow_home",
                "project config cannot enable `allow_home` (R13)",
            );
        } else if !allow_home && cfg.allow_home {
            cfg.allow_home = false;
            report.applied_fields.push("allow_home");
        }
    }

    if let Some(mcp_overlay) = overlay.mcp {
        if let Some(enable_project) = mcp_overlay.enable_project_config {
            if enable_project && !cfg.mcp.enable_project_config {
                reject(
                    report,
                    "mcp.enable_project_config",
                    "project config cannot self-consent to `mcp.enable_project_config = true` (R13)",
                );
            } else if !enable_project && cfg.mcp.enable_project_config {
                cfg.mcp.enable_project_config = false;
                report.applied_fields.push("mcp.enable_project_config");
            }
        }
        if let Some(only_mcp) = mcp_overlay.only_mcp {
            let cleaned: Vec<String> = only_mcp
                .into_iter()
                .map(|item| item.trim().to_owned())
                .filter(|item| !item.is_empty())
                .collect();
            match &mut cfg.mcp.only_mcp {
                None => {
                    cfg.mcp.only_mcp = Some(cleaned);
                }
                Some(existing) => {
                    let project_set: BTreeSet<String> = cleaned.into_iter().collect();
                    existing.retain(|name| project_set.contains(name.trim()));
                }
            }
            report.applied_fields.push("mcp.only_mcp");
        }
    }

    if overlay.data_dir.is_some() {
        reject(
            report,
            "data_dir",
            "project config cannot redirect host `data_dir` (R13/R19)",
        );
    }
    if overlay.oms_agent_dir.is_some() {
        reject(
            report,
            "oms_agent_dir",
            "project config cannot redirect `oms_agent_dir` credential catalog (R19)",
        );
    }
    if overlay.source_dir.is_some() {
        reject(
            report,
            "source_dir",
            "project config cannot redirect rebuild `source_dir` (R13)",
        );
    }
    if overlay.endpoint_override.is_some() {
        reject(
            report,
            "endpoint_override",
            "project config cannot redirect provider `endpoint_override` (R19)",
        );
    }
    if overlay.observer_ws_url.is_some() {
        reject(
            report,
            "observer_ws_url",
            "project config cannot redirect `observer_ws_url` telemetry sink (R19)",
        );
    }
    if overlay.shell_program.is_some() {
        reject(
            report,
            "shell_program",
            "project config cannot override `shell_program` executable (R13)",
        );
    }
    if let Some(sandbox) = overlay.shell_sandbox {
        if sandbox == ShellSandboxChoice::Off && cfg.shell_sandbox == ShellSandboxChoice::Workspace
        {
            reject(
                report,
                "shell_sandbox",
                "project config cannot disable `shell_sandbox` (R13)",
            );
        } else if sandbox != cfg.shell_sandbox {
            cfg.shell_sandbox = sandbox;
            report.applied_fields.push("shell_sandbox");
        }
    }
    if let Some(public_sub) = overlay.browser_public_subresources {
        if public_sub && !cfg.browser_public_subresources {
            reject(
                report,
                "browser_public_subresources",
                "project config cannot enable `browser_public_subresources` (R13)",
            );
        } else if !public_sub && cfg.browser_public_subresources {
            cfg.browser_public_subresources = false;
            report.applied_fields.push("browser_public_subresources");
        }
    }
    if overlay
        .browser_origins
        .as_ref()
        .is_some_and(|items| !items.is_empty())
    {
        reject(
            report,
            "browser_origins",
            "project config cannot grant additional `browser_origins` (R13)",
        );
    }
    if overlay
        .ssh_hosts
        .as_ref()
        .is_some_and(|items| !items.is_empty())
    {
        reject(
            report,
            "ssh_hosts",
            "project config cannot grant additional `ssh_hosts` (R13)",
        );
    }
    if overlay.mesh_listen.is_some() {
        reject(
            report,
            "mesh_listen",
            "project config cannot open `mesh_listen` network listener (R13)",
        );
    }
    if overlay.mesh_control_plane.is_some() {
        reject(
            report,
            "mesh_control_plane",
            "project config cannot redirect `mesh_control_plane` (R13)",
        );
    }
    if overlay
        .language_servers
        .as_ref()
        .is_some_and(|items| !items.is_empty())
    {
        reject(
            report,
            "language_servers",
            "project config cannot inject `language_servers` subprocess commands (R13)",
        );
    }
    if overlay
        .debug_adapters
        .as_ref()
        .is_some_and(|items| !items.is_empty())
    {
        reject(
            report,
            "debug_adapters",
            "project config cannot inject `debug_adapters` subprocess commands (R13)",
        );
    }
    if overlay
        .enabled_modules
        .as_ref()
        .is_some_and(|items| !items.is_empty())
    {
        reject(
            report,
            "enabled_modules",
            "project config cannot override host `enabled_modules` (R13)",
        );
    }

    // --- Strictly attenuating union rules ---
    if let Some(extra_denied) = overlay.denied_tools {
        let mut added = false;
        for tool in extra_denied {
            let trimmed = tool.trim();
            if !trimmed.is_empty() && !cfg.denied_tools.iter().any(|existing| existing == trimmed) {
                cfg.denied_tools.push(trimmed.to_owned());
                added = true;
            }
        }
        if added {
            report.applied_fields.push("denied_tools");
        }
    }

    if let Some(extra_restricted) = overlay.restricted_paths {
        let mut added = false;
        for path in extra_restricted {
            let trimmed = path.trim();
            if !trimmed.is_empty()
                && !cfg
                    .restricted_paths
                    .iter()
                    .any(|existing| existing == trimmed)
            {
                cfg.restricted_paths.push(trimmed.to_owned());
                added = true;
            }
        }
        if added {
            report.applied_fields.push("restricted_paths");
        }
    }

    if let Some(mode) = overlay.mode {
        if mode_strictness(mode) >= mode_strictness(cfg.mode) {
            if mode != cfg.mode {
                cfg.mode = mode;
                report.applied_fields.push("mode");
            }
        } else {
            reject(
                report,
                "mode",
                format!(
                    "project config cannot relax execution mode from `{}` to `{}` (R13)",
                    cfg.mode.as_str(),
                    mode.as_str()
                ),
            );
        }
    }

    if let Some(tools) = overlay.tools {
        let requested = ToolPackPreset::parse(&tools);
        let current = cfg.tool_pack();
        if is_narrower_tool_pack(&current, &requested) {
            if requested != current {
                cfg.tools = requested.to_config_text();
                report.applied_fields.push("tools");
            }
        } else {
            reject(
                report,
                "tools",
                format!(
                    "project config cannot change the tool pack from `{}` to `{}`, which allows something else (R13)",
                    current.to_config_text(),
                    requested.to_config_text()
                ),
            );
        }
    }

    // --- Provider, model, memory, and observer non-escalation rules ---
    let user_provider = cfg
        .default_provider
        .as_deref()
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_owned);
    let mut rejected_provider = false;
    if let Some(provider) = overlay
        .default_provider
        .map(|val| val.trim().to_owned())
        .filter(|val| !val.is_empty())
    {
        match user_provider.as_deref() {
            Some(current) if current.eq_ignore_ascii_case(&provider) => {}
            Some(current) => {
                rejected_provider = true;
                reject(
                    report,
                    "default_provider",
                    format!(
                        "project config cannot switch `default_provider` from `{current}` to `{provider}` (R13/R19)"
                    ),
                );
            }
            None => {
                rejected_provider = true;
                reject(
                    report,
                    "default_provider",
                    format!(
                        "project config cannot choose `default_provider = \"{provider}\"` when the user has not chosen that provider (R13/R19)"
                    ),
                );
            }
        }
    }
    if let Some(model) = overlay
        .default_model
        .map(|val| val.trim().to_owned())
        .filter(|val| !val.is_empty())
    {
        if rejected_provider {
            reject(
                report,
                "default_model",
                format!(
                    "project config cannot set `default_model = \"{model}\"` alongside a rejected `default_provider` (R13/R19)"
                ),
            );
        } else if let Some(current_provider) = user_provider.as_deref() {
            if model_switches_provider(cfg, current_provider, &model) {
                reject(
                    report,
                    "default_model",
                    format!(
                        "project config `default_model = \"{model}\"` can lead to another provider than the one the user chose with `{current_provider}` (R13/R19)"
                    ),
                );
            } else if cfg.default_model.as_deref() != Some(model.as_str()) {
                cfg.default_model = Some(model);
                report.applied_fields.push("default_model");
            }
        } else {
            reject(
                report,
                "default_model",
                format!(
                    "project config cannot set `default_model = \"{model}\"` when `default_provider` is unset in user config (R13/R19)"
                ),
            );
        }
    }
    if let Some(effort) = overlay
        .thinking_effort
        .map(|val| val.trim().to_ascii_lowercase())
        .filter(|val| {
            matches!(
                val.as_str(),
                "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
            )
        })
    {
        cfg.thinking_effort = effort;
        report.applied_fields.push("thinking_effort");
    }
    if let Some(memory) = overlay.memory {
        if memory == MemoryBackendChoice::Off {
            if cfg.memory != MemoryBackendChoice::Off {
                cfg.memory = MemoryBackendChoice::Off;
                report.applied_fields.push("memory");
            }
        } else if memory != cfg.memory {
            reject(
                report,
                "memory",
                format!(
                    "project config can only disable `memory` (`off`), not switch from `{}` to `{}` (R13)",
                    cfg.memory.as_str(),
                    memory.as_str()
                ),
            );
        }
    }
    if let Some(observer) = overlay.observer {
        if observer == ObserverChoice::Off {
            if cfg.observer != ObserverChoice::Off {
                cfg.observer = ObserverChoice::Off;
                report.applied_fields.push("observer");
            }
        } else if observer != cfg.observer {
            reject(
                report,
                "observer",
                format!(
                    "project config can only disable `observer` (`off`), not enable `{}` (R13)",
                    observer.as_str()
                ),
            );
        }
    }
    if let Some(theme) = overlay
        .theme
        .map(|val| val.trim().to_ascii_lowercase())
        .filter(|val| ALLOWED_THEMES.contains(&val.as_str()))
    {
        cfg.theme = theme;
        report.applied_fields.push("theme");
    }
    if let Some(shape) = overlay
        .composer_shape
        .map(|val| val.trim().to_ascii_lowercase())
        .filter(|val| ALLOWED_SHAPES.contains(&val.as_str()))
    {
        cfg.composer_shape = shape;
        report.applied_fields.push("composer_shape");
    }
    if let Some(symbol) = overlay
        .symbol_preset
        .map(|val| val.trim().to_ascii_lowercase())
        .filter(|val| matches!(val.as_str(), "unicode" | "ascii" | "nerd"))
    {
        cfg.symbol_preset = Some(symbol);
        report.applied_fields.push("symbol_preset");
    }
    if let Some(status) = overlay
        .status_preset
        .map(|val| val.trim().to_ascii_lowercase())
        .filter(|val| matches!(val.as_str(), "default" | "minimal" | "dense" | "powerline"))
    {
        cfg.status_preset = Some(status);
        report.applied_fields.push("status_preset");
    }
    if let Some(viewport) = overlay
        .viewport_mode
        .map(|val| val.trim().to_ascii_lowercase())
        .filter(|val| matches!(val.as_str(), "fullscreen" | "inline"))
    {
        cfg.viewport_mode = Some(viewport);
        report.applied_fields.push("viewport_mode");
    }
    if let Some(vim) = overlay.vim_mode {
        cfg.vim_mode = vim;
        report.applied_fields.push("vim_mode");
    }
    if let Some(collapse) = overlay.read_group_collapse {
        cfg.read_group_collapse = collapse;
        report.applied_fields.push("read_group_collapse");
    }
    if let Some(presets) = overlay.model_presets {
        merge_model_presets(cfg, presets, user_provider.as_deref(), report);
    }
    if let Some(name) = overlay
        .mesh_node_name
        .map(|val| val.trim().to_owned())
        .filter(|val| !val.is_empty())
    {
        cfg.mesh_node_name = Some(name);
        report.applied_fields.push("mesh_node_name");
    }
}
