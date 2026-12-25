//! A checked value of one setting, and where it is kept.

use oms_frontend_tui::{
    ComposerShapeId, OmsTheme, SettingKey, StatusBarPreset, SymbolPreset, ThinkingEffort,
    ViewportMode,
};

use super::{bool_text, on_off_text};
use crate::{
    config::{
        ApprovalModeChoice, ExecutionModeChoice, MemoryBackendChoice, ObserverChoice,
        OmsNextConfig, OmsResult, ShellSandboxChoice, ToolPackPreset,
    },
    runtime_stack::RuntimeLaunchOptions,
    tools::is_tool_pack,
    tui::LaunchFlags,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tui) enum SettingValue {
    ApprovalMode(ApprovalModeChoice),
    ShellSandbox(ShellSandboxChoice),
    BrowserPublicSubresources(bool),
    ThinkingEffort(ThinkingEffort),
    ExecutionMode(ExecutionModeChoice),
    ToolPack(ToolPackPreset),
    Memory(MemoryBackendChoice),
    Observer(ObserverChoice),
    /// The interface uses this and the next one before it sends them.
    Theme(String),
    ComposerShape(ComposerShapeId),
    SymbolPreset(SymbolPreset),
    StatusPreset(StatusBarPreset),
    ViewportMode(ViewportMode),
    VimMode(bool),
    ReadGroupCollapse(bool),
    /// Persisted resolved default provider (`oms-catalog` or built-in `ProviderKind::as_str`).
    DefaultProvider(String),
    /// Persisted resolved default model (`provider/model` for catalog or `model_id` for built-in).
    DefaultModel(String),
}

fn parse_bool(text: &str) -> Option<bool> {
    match text {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn parse_on_off(text: &str) -> Option<bool> {
    match text {
        "on" | "true" => Some(true),
        "off" | "false" => Some(false),
        _ => None,
    }
}

impl SettingValue {
    pub(super) fn parse(key: SettingKey, text: &str) -> OmsResult<Self> {
        let value = match key {
            SettingKey::ApprovalMode => ApprovalModeChoice::parse(text).map(Self::ApprovalMode),
            SettingKey::ShellSandbox => ShellSandboxChoice::parse(text).map(Self::ShellSandbox),
            SettingKey::BrowserPublicSubresources => {
                parse_bool(text).map(Self::BrowserPublicSubresources)
            }
            SettingKey::ThinkingEffort => ThinkingEffort::parse(text).map(Self::ThinkingEffort),
            SettingKey::ExecutionMode => ExecutionModeChoice::parse(text).map(Self::ExecutionMode),
            SettingKey::ToolPack => Some(Self::ToolPack(parse_tool_pack(text)?)),
            SettingKey::Memory => MemoryBackendChoice::parse(text)
                .filter(|choice| {
                    cfg!(feature = "memory-mnemopi") || *choice != MemoryBackendChoice::Mnemopi
                })
                .map(Self::Memory),
            SettingKey::Observer => ObserverChoice::parse(text)
                .filter(|choice| {
                    cfg!(feature = "observer-observational")
                        || *choice != ObserverChoice::Observational
                })
                .map(Self::Observer),
            SettingKey::Theme => OmsTheme::builtin(text).map(|theme| Self::Theme(theme.name)),
            SettingKey::ComposerShape => ComposerShapeId::parse(text).map(Self::ComposerShape),
            SettingKey::SymbolPreset => SymbolPreset::parse(text).map(Self::SymbolPreset),
            SettingKey::StatusPreset => StatusBarPreset::parse(text).map(Self::StatusPreset),
            SettingKey::ViewportMode => ViewportMode::parse(text).map(Self::ViewportMode),
            SettingKey::VimMode => parse_on_off(text).map(Self::VimMode),
            SettingKey::ReadGroupCollapse => parse_on_off(text).map(Self::ReadGroupCollapse),
            SettingKey::ExpandedOutput
            | SettingKey::DefaultProvider
            | SettingKey::DefaultModel
            | SettingKey::ConfigPath
            | SettingKey::DeniedTools
            | SettingKey::RestrictedPaths
            | SettingKey::MeshListen
            | SettingKey::MeshControlPlane
            | SettingKey::MeshNodeName => {
                return Err(format!("`{}` cannot be changed here.", key.name()));
            }
        };
        value.ok_or_else(|| format!("`{}` cannot be `{text}` in this build.", key.name()))
    }

    /// Set the value in a config.
    pub(in crate::tui) fn write_to(&self, cfg: &mut OmsNextConfig) {
        match self {
            Self::ApprovalMode(mode) => cfg.approval_mode = *mode,
            Self::ShellSandbox(sandbox) => cfg.shell_sandbox = *sandbox,
            Self::BrowserPublicSubresources(allowed) => cfg.browser_public_subresources = *allowed,
            Self::ThinkingEffort(effort) => {
                effort.as_str().clone_into(&mut cfg.thinking_effort);
            }
            Self::ExecutionMode(mode) => cfg.mode = *mode,
            Self::ToolPack(pack) => cfg.tools = pack.to_config_text(),
            Self::Memory(backend) => cfg.memory = *backend,
            Self::Observer(observer) => cfg.observer = *observer,
            Self::Theme(name) => cfg.theme.clone_from(name),
            Self::ComposerShape(shape) => shape.as_str().clone_into(&mut cfg.composer_shape),
            Self::SymbolPreset(preset) => {
                cfg.symbol_preset = Some(preset.as_str().to_owned());
            }
            Self::StatusPreset(preset) => {
                cfg.status_preset = Some(preset.as_str().to_owned());
            }
            Self::ViewportMode(mode) => {
                cfg.viewport_mode = Some(mode.as_str().to_owned());
            }
            Self::VimMode(enabled) => cfg.vim_mode = *enabled,
            Self::ReadGroupCollapse(enabled) => cfg.read_group_collapse = *enabled,
            Self::DefaultProvider(provider) => cfg.default_provider = Some(provider.clone()),
            Self::DefaultModel(model) => cfg.default_model = Some(model.clone()),
        }
    }

    /// Remove the option that would win over the value in the config.
    pub(super) fn clear_override(&self, opts: &mut RuntimeLaunchOptions) {
        match self {
            Self::ApprovalMode(_) => opts.approval_mode_override = None,
            Self::ThinkingEffort(_) => opts.thinking_effort_override = None,
            Self::ExecutionMode(_) => opts.mode_override = None,
            Self::ToolPack(_) => opts.tools_override = None,
            Self::Memory(_) => opts.memory_override = None,
            Self::Observer(_) => opts.observer_override = None,
            Self::DefaultProvider(_) => opts.provider_override = None,
            Self::DefaultModel(_) => opts.model_override = None,
            Self::ShellSandbox(_)
            | Self::BrowserPublicSubresources(_)
            | Self::Theme(_)
            | Self::ComposerShape(_)
            | Self::SymbolPreset(_)
            | Self::StatusPreset(_)
            | Self::ViewportMode(_)
            | Self::VimMode(_)
            | Self::ReadGroupCollapse(_) => {}
        }
    }

    /// The same for the look of the interface.
    pub(super) fn clear_look(&self, launch: &mut LaunchFlags) {
        match self {
            Self::Theme(_) => launch.theme = None,
            Self::ComposerShape(_) => launch.shape = None,
            Self::ApprovalMode(_)
            | Self::ShellSandbox(_)
            | Self::BrowserPublicSubresources(_)
            | Self::ThinkingEffort(_)
            | Self::ExecutionMode(_)
            | Self::ToolPack(_)
            | Self::Memory(_)
            | Self::Observer(_)
            | Self::SymbolPreset(_)
            | Self::StatusPreset(_)
            | Self::ViewportMode(_)
            | Self::VimMode(_)
            | Self::ReadGroupCollapse(_)
            | Self::DefaultProvider(_)
            | Self::DefaultModel(_) => {}
        }
    }

    pub(super) const fn effort(&self) -> Option<ThinkingEffort> {
        match self {
            Self::ThinkingEffort(effort) => Some(*effort),
            Self::ApprovalMode(_)
            | Self::ShellSandbox(_)
            | Self::BrowserPublicSubresources(_)
            | Self::ExecutionMode(_)
            | Self::ToolPack(_)
            | Self::Memory(_)
            | Self::Observer(_)
            | Self::Theme(_)
            | Self::ComposerShape(_)
            | Self::SymbolPreset(_)
            | Self::StatusPreset(_)
            | Self::ViewportMode(_)
            | Self::VimMode(_)
            | Self::ReadGroupCollapse(_)
            | Self::DefaultProvider(_)
            | Self::DefaultModel(_) => None,
        }
    }

    /// What the user should read after the change. `None` if the screen already shows it.
    pub(super) fn confirmation(&self) -> Option<String> {
        let (key, value) = match self {
            Self::ApprovalMode(mode) => (SettingKey::ApprovalMode, mode.as_str().to_owned()),
            Self::ShellSandbox(sandbox) => (SettingKey::ShellSandbox, sandbox.as_str().to_owned()),
            Self::BrowserPublicSubresources(allowed) => (
                SettingKey::BrowserPublicSubresources,
                bool_text(*allowed).to_owned(),
            ),
            Self::ThinkingEffort(effort) => {
                (SettingKey::ThinkingEffort, effort.as_str().to_owned())
            }
            Self::ExecutionMode(mode) => (SettingKey::ExecutionMode, mode.as_str().to_owned()),
            Self::ToolPack(pack) => (SettingKey::ToolPack, pack.to_config_text()),
            Self::Memory(backend) => (SettingKey::Memory, backend.as_str().to_owned()),
            Self::Observer(observer) => (SettingKey::Observer, observer.as_str().to_owned()),
            Self::SymbolPreset(preset) => (SettingKey::SymbolPreset, preset.as_str().to_owned()),
            Self::StatusPreset(preset) => (SettingKey::StatusPreset, preset.as_str().to_owned()),
            Self::ViewportMode(mode) => (SettingKey::ViewportMode, mode.as_str().to_owned()),
            Self::VimMode(enabled) => (SettingKey::VimMode, on_off_text(*enabled).to_owned()),
            Self::ReadGroupCollapse(enabled) => (
                SettingKey::ReadGroupCollapse,
                on_off_text(*enabled).to_owned(),
            ),
            Self::Theme(_)
            | Self::ComposerShape(_)
            | Self::DefaultProvider(_)
            | Self::DefaultModel(_) => return None,
        };
        let meaning = key
            .choices()
            .into_iter()
            .find(|choice| choice.value == value)
            .map_or_default(|choice| format!(": {}", choice.description));
        Some(format!("{} is now `{value}`{meaning}.", key.label()))
    }
}

/// A pack by its name, or a list of tools. An unknown name is an error, so that a typing mistake
/// does not take all tools away.
fn parse_tool_pack(text: &str) -> OmsResult<ToolPackPreset> {
    let pack = ToolPackPreset::parse(text);
    if let ToolPackPreset::Custom(names) = &pack {
        let unknown: Vec<&str> = names
            .iter()
            .map(String::as_str)
            .filter(|name| !is_tool_pack(name))
            .collect();
        if !unknown.is_empty() {
            return Err(format!(
                "There is no tool pack `{}`. `/tools` lists them.",
                unknown.join("`, `")
            ));
        }
    }
    Ok(pack)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_value_that_is_offered_is_kept_in_the_config() {
        for key in SettingKey::ALL {
            for choice in key.choices() {
                let is_missing_here = match (key, choice.value) {
                    (SettingKey::Memory, "mnemopi") => !cfg!(feature = "memory-mnemopi"),
                    (SettingKey::Observer, "observational") => {
                        !cfg!(feature = "observer-observational")
                    }
                    (SettingKey::ExpandedOutput, _) => true,
                    _ => false,
                };
                let parsed = SettingValue::parse(key, choice.value);
                assert_eq!(parsed.is_err(), is_missing_here, "{key:?} {choice:?}");
                let Ok(value) = parsed else {
                    continue;
                };
                let mut cfg = OmsNextConfig::default();
                value.write_to(&mut cfg);
                let text = toml::to_string(&cfg).unwrap();
                let reloaded: OmsNextConfig = toml::from_str(&text).unwrap();
                match key {
                    SettingKey::VimMode => {
                        assert_eq!(
                            reloaded.vim_mode,
                            choice.value == "on",
                            "{key:?} {choice:?}"
                        );
                    }
                    SettingKey::ReadGroupCollapse => {
                        assert_eq!(
                            reloaded.read_group_collapse,
                            choice.value == "on",
                            "{key:?} {choice:?}"
                        );
                    }
                    SettingKey::BrowserPublicSubresources => {
                        let line = format!(" = {}\n", choice.value);
                        assert!(text.contains(&line), "{key:?} {choice:?}: {text}");
                    }
                    _ => {
                        let line = format!(" = \"{}\"\n", choice.value);
                        assert!(text.contains(&line), "{key:?} {choice:?}: {text}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_list_of_tools_is_taken_and_a_typing_mistake_is_not() {
        assert_eq!(
            SettingValue::parse(SettingKey::ToolPack, "files, Board"),
            Ok(SettingValue::ToolPack(ToolPackPreset::Custom(vec![
                "files".to_owned(),
                "board".to_owned()
            ])))
        );
        let problem = SettingValue::parse(SettingKey::ToolPack, "files,shel").unwrap_err();
        assert!(problem.contains("`shel`"), "{problem}");
    }
}
