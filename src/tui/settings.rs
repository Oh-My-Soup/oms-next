//! The settings: what is in effect, and what happens when the user changes one.

#[cfg(test)]
#[cfg(feature = "provider-ollama")]
mod reload_tests;
mod value;

use std::{
    collections::{BTreeMap, VecDeque},
    mem::discriminant,
    path::PathBuf,
};

use oms_frontend_tui::{
    ApprovalIndicator, ComposerShapeId, InteractiveRuntimeUpdate, SettingChange, SettingKey,
    SettingRow, SettingsSnapshot, WorkerRequest,
};
use tokio::sync::{mpsc, watch};

pub(super) use self::value::SettingValue;
use super::{
    TuiWorkerState,
    model_commands::model_name,
    stack_switch::{StackChange, StackStart, hot_swap_stack, show_no_runtime},
};
use crate::{
    config::{
        ApprovalModeChoice, CONFIG_HOME_UNKNOWN, ExecutionModeChoice, MemoryBackendChoice,
        ObserverChoice, OmsNextConfig, OmsResult, SHELL_SANDBOX_AVAILABLE, ShellSandboxChoice,
        ToolPackPreset, default_config_path,
    },
    modules::normalize_feature_list,
    providers::parse_model_target_for_provider,
    runtime_stack::RuntimeLaunchOptions,
};

/// The code of the notices.
const CODE: &str = "SETTINGS";

/// Changes that are applied together. Of several values for one setting, the last one counts.
#[derive(Debug, Default)]
pub(super) struct SettingChanges {
    values: BTreeMap<SettingKey, String>,
    last_number: u64,
}

impl SettingChanges {
    pub(super) fn new(key: SettingKey, change: SettingChange) -> Self {
        let mut changes = Self::default();
        changes.add(key, change);
        changes
    }

    pub(super) fn add(&mut self, key: SettingKey, change: SettingChange) {
        self.last_number = self.last_number.max(change.number);
        self.values.insert(key, change.value);
    }

    /// Add the changes that are next in line, so that going through the values of a setting starts
    /// one runtime and not one for each value. The first other request goes back to `waiting`,
    /// which comes before `requests`.
    pub(super) fn add_waiting(
        &mut self,
        waiting: &mut VecDeque<WorkerRequest>,
        requests: &mut mpsc::Receiver<WorkerRequest>,
    ) {
        while let Some(request) = waiting.pop_front().or_else(|| requests.try_recv().ok()) {
            match request {
                WorkerRequest::ChangeSetting { key, change } => self.add(key, change),
                other @ (WorkerRequest::Prompt(_)
                | WorkerRequest::Command(_)
                | WorkerRequest::Action(_)) => {
                    waiting.push_front(other);
                    return;
                }
            }
        }
    }

    /// The values that exist, and why the others were refused.
    fn check(self) -> (Vec<SettingValue>, Vec<String>) {
        let mut values = Vec::new();
        let mut problems = Vec::new();
        for (key, text) in self.values {
            match SettingValue::parse(key, &text) {
                Ok(value) => values.push(value),
                Err(problem) => problems.push(problem),
            }
        }
        (values, problems)
    }
}

/// The settings that a runtime is built with, except for the effort: the model can name one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RuntimeSettings {
    approval_mode: ApprovalModeChoice,
    shell_sandbox: ShellSandboxChoice,
    browser_public_subresources: bool,
    mode: ExecutionModeChoice,
    tools: ToolPackPreset,
    memory: MemoryBackendChoice,
    observer: ObserverChoice,
}

impl RuntimeSettings {
    fn of(cfg: &OmsNextConfig, opts: &RuntimeLaunchOptions) -> Self {
        Self {
            approval_mode: opts.approval_mode(cfg),
            shell_sandbox: cfg.shell_sandbox,
            browser_public_subresources: cfg.browser_public_subresources,
            mode: opts.mode_override.unwrap_or(cfg.mode),
            tools: opts
                .tools_override
                .clone()
                .unwrap_or_else(|| cfg.tool_pack()),
            memory: opts.memory_override.unwrap_or(cfg.memory),
            observer: opts.observer_override.unwrap_or(cfg.observer),
        }
    }
}

/// Use and save the changed settings. Returns whether the program is ending.
pub(super) async fn apply_setting_changes(
    state: &mut TuiWorkerState,
    changes: SettingChanges,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    state.applied_change = state.applied_change.max(changes.last_number);
    state.setting_problem = None;
    let (values, problems) = changes.check();
    if !problems.is_empty() {
        let problem = problems.join(" ");
        state.ui.warning(CODE, problem.clone()).await;
        state.setting_problem = Some(problem);
    }
    if values.is_empty() {
        return false;
    }
    match apply_values(state, &values, shutdown_rx).await {
        StackStart::Running => false,
        StackStart::Failed(reason) => {
            state.setting_problem = Some(format!("The change did not work: {reason}"));
            false
        }
        StackStart::ShuttingDown => true,
    }
}

/// Use `values`, and save them unless they do not work.
pub(super) async fn apply_values(
    state: &mut TuiWorkerState,
    values: &[SettingValue],
    shutdown_rx: &mut watch::Receiver<bool>,
) -> StackStart {
    let mut change = StackChange::none(state);
    for value in values {
        value.write_to(&mut change.cfg);
        value.clear_override(&mut change.opts);
        if let Some(effort) = value.effort() {
            // An effort behind the name of the model would win over the one in the config.
            change.opts.thinking_effort_override = Some(effort.as_str().to_owned());
            change.effort = Some(effort);
        }
    }
    let started = use_settings(state, change, shutdown_rx).await;
    if !matches!(started, StackStart::Failed(_)) {
        save_values(state, values).await;
    }
    started
}

/// Let the settings of `change` take effect, with a new runtime if they are about it.
async fn use_settings(
    state: &mut TuiWorkerState,
    change: StackChange,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> StackStart {
    let is_same_runtime = change
        .effort
        .is_none_or(|effort| effort == state.current_effort)
        && RuntimeSettings::of(&change.cfg, &change.opts)
            == RuntimeSettings::of(&state.cfg, &state.opts);
    if state.active.is_some() && !is_same_runtime {
        return Box::pin(hot_swap_stack(state, change, CODE, shutdown_rx)).await;
    }
    state.cfg = change.cfg;
    state.opts = change.opts;
    state.current_effort = change.effort.unwrap_or(state.current_effort);
    if state.active.is_none() && !is_same_runtime {
        show_no_runtime(state).await;
    }
    StackStart::Running
}

/// Save changes that the program has no time to use any more.
pub(super) async fn save_setting_changes(state: &mut TuiWorkerState, changes: SettingChanges) {
    let (values, _) = changes.check();
    if !values.is_empty() {
        save_values(state, &values).await;
    }
}

/// Apply and persist already-validated [`SettingValue`] entries into `state.cfg` and the config
/// file, queuing them in `state.unsaved` for retry if the write fails.
pub(super) async fn persist_setting_values(state: &mut TuiWorkerState, values: &[SettingValue]) {
    if values.is_empty() {
        return;
    }
    for value in values {
        value.write_to(&mut state.cfg);
        value.clear_override(&mut state.opts);
    }
    save_values(state, values).await;
}

/// Write settings that are in effect into the config file, and tell the user.
async fn save_values(state: &mut TuiWorkerState, values: &[SettingValue]) {
    let saved = write_config(state, values);
    state.unsaved.retain(|old| {
        let mut new = values.iter();
        !new.any(|value| discriminant(value) == discriminant(old))
    });
    let mut what: Vec<String> = values
        .iter()
        .filter_map(SettingValue::confirmation)
        .collect();
    if state.opts.auto_approve
        && values
            .iter()
            .any(|value| matches!(value, SettingValue::ApprovalMode(_)))
    {
        what.push("`--auto-approve` still answers every question in this run.".to_owned());
    }
    match saved {
        Ok((saved, path)) => {
            for value in values {
                value.clear_override(&mut state.launch.opts);
                value.clear_look(&mut state.launch);
            }
            let named_effort = saved
                .default_model
                .as_deref()
                .and_then(|model| parse_model_target_for_provider(model, None).2)
                .filter(|_| values.iter().any(|value| value.effort().is_some()));
            // Everybody sees a new theme.
            if !what.is_empty() {
                let text = format!("{}\nSaved in `{}`.", what.join("\n"), path.display());
                state.ui.success(CODE, text).await;
            }
            if let Some(effort) = named_effort.filter(|effort| *effort != saved.thinking_effort) {
                let text = format!(
                    "The next start uses the effort `{effort}` again, because `default_model` in the config ends with it."
                );
                state.ui.warning(CODE, text).await;
            }
        }
        Err(problem) => {
            let text = format!("Not saved, so it holds only for now: {problem}");
            let lines: Vec<String> = what.into_iter().chain([text.clone()]).collect();
            state.ui.warning(CODE, lines.join("\n")).await;
            state.setting_problem = Some(text);
            state.unsaved.extend_from_slice(values);
        }
    }
}

/// Change only `values` in the config file.
fn write_config(
    state: &TuiWorkerState,
    values: &[SettingValue],
) -> OmsResult<(OmsNextConfig, PathBuf)> {
    edit_config_file(state, |saved| {
        for value in values {
            value.write_to(saved);
        }
    })
}

/// Change the config file. What holds only for this run or this project does not get into it.
pub(super) fn edit_config_file(
    state: &TuiWorkerState,
    edit: impl FnOnce(&mut OmsNextConfig),
) -> OmsResult<(OmsNextConfig, PathBuf)> {
    let path = config_path(state)
        .ok_or_else(|| format!("the config folder is not known ({CONFIG_HOME_UNKNOWN})"))?;
    let mut saved = OmsNextConfig::load_from_path(&path)?;
    edit(&mut saved);
    saved.save_to_path(&path)?;
    Ok((saved, path))
}

/// Add modules to those in the config file. Returns the new ones.
pub(super) fn add_modules(state: &TuiWorkerState, names: &[String]) -> OmsResult<Vec<String>> {
    let mut added = normalize_feature_list(names);
    edit_config_file(state, |saved| {
        let known = normalize_feature_list(&saved.enabled_modules);
        added.retain(|feature| !known.contains(feature));
        saved.enabled_modules.extend(added.iter().cloned());
    })?;
    Ok(added)
}

/// The config file in use.
pub(super) fn config_path(state: &TuiWorkerState) -> Option<PathBuf> {
    state.config_path.clone().or_else(default_config_path)
}

/// Read the config file again. The options of the command line, the model and the mode in use,
/// changes that could not be saved, the goal and the session stay. Returns whether the program is
/// ending.
pub(super) async fn handle_reload_command(
    state: &mut TuiWorkerState,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    const CODE: &str = "RELOAD";
    let loaded = match config_path(state) {
        // The defaults would drop the rules that are in effect.
        Some(path) if !path.exists() => Err(format!("there is no file `{}`", path.display())),
        Some(path) => OmsNextConfig::load_from_path(&path).map(|cfg| (cfg, path)),
        None => Err(format!(
            "the config folder is not known ({CONFIG_HOME_UNKNOWN})"
        )),
    };
    let (mut cfg, path) = match loaded {
        Ok(loaded) => loaded,
        Err(problem) => {
            let text = format!("The config was not read, so nothing has changed: {problem}");
            state.ui.error(CODE, text).await;
            return false;
        }
    };
    state.launch.apply_look(&mut cfg);
    let mut security_notices = cfg.sanitize_workspace_config(Some(&path), &state.opts.workspace);
    match cfg.apply_project_config(&state.opts.workspace) {
        Ok(report) => security_notices.extend(report.notices()),
        Err(problem) => {
            let text =
                format!("The project config was not read, so nothing has changed: {problem}");
            state.ui.error(CODE, text).await;
            return false;
        }
    }

    let mut opts = state.launch.opts.clone();
    for value in &state.unsaved {
        value.write_to(&mut cfg);
        value.clear_override(&mut opts);
    }
    // The conversation must not go to another server, and the agent must not get rights back, only
    // because of another setting.
    opts.routing = state.opts.routing.clone();
    opts.mode_override = state.opts.mode_override;
    opts.goal_override.clone_from(&state.opts.goal_override);
    opts.session_id = state.opts.session_id;
    opts.branch_id = state.opts.branch_id;
    opts.require_existing_session = state.opts.require_existing_session;
    let change = StackChange {
        cfg,
        opts,
        ..StackChange::none(state)
    };
    if state.active.is_some() {
        match hot_swap_stack(state, change, CODE, shutdown_rx).await {
            StackStart::Running => {}
            StackStart::Failed(_) => return false,
            StackStart::ShuttingDown => return true,
        }
    } else {
        state.cfg = change.cfg;
        state.opts = change.opts;
        state.current_effort = state.configured_effort();
        show_no_runtime(state).await;
    }
    state
        .ui
        .send(InteractiveRuntimeUpdate::Appearance {
            theme_name: Some(state.cfg.theme.clone()),
            composer_shape: ComposerShapeId::parse(&state.cfg.composer_shape),
        })
        .await;
    let mode = state.mode().as_str();
    let in_use = match &state.active {
        Some(live) => format!(
            "Its settings are in effect, except for the provider, the model and the endpoint: this session stays with {}. `/provider <name>` uses those of the config. The effort is {}, and the mode is {mode}.",
            model_name(&live.stack.provider_spec),
            state.current_effort.as_str()
        ),
        None => format!("Its settings are in effect. The mode is {mode}."),
    };
    state
        .ui
        .success(CODE, format!("Read `{}`. {in_use}", path.display()))
        .await;
    for notice in security_notices {
        state.ui.warning("APPROVAL", notice).await;
    }
    false
}

/// Tell the interface which settings are in effect, if that is news.
pub(super) async fn send_settings(state: &mut TuiWorkerState) {
    let snapshot = snapshot(state);
    if state.sent_settings.as_ref() != Some(&snapshot) {
        state.sent_settings = Some(snapshot.clone());
        state
            .ui
            .send(InteractiveRuntimeUpdate::Settings(snapshot))
            .await;
    }
}

pub(super) fn snapshot(state: &TuiWorkerState) -> SettingsSnapshot {
    let used = RuntimeSettings::of(&state.cfg, &state.opts);
    let saved = &state.cfg;
    let none_or_list = |items: &[String]| {
        if items.is_empty() {
            "none".to_owned()
        } else {
            format!("{}: {}", items.len(), items.join(", "))
        }
    };

    let mut approval = choice_row(
        SettingKey::ApprovalMode,
        used.approval_mode.as_str(),
        saved.approval_mode.as_str(),
    );
    if state.opts.auto_approve {
        approval.note = Some("`--auto-approve` answers every question in this run".to_owned());
    }
    let mut sandbox = choice_row(
        SettingKey::ShellSandbox,
        used.shell_sandbox.as_str(),
        saved.shell_sandbox.as_str(),
    );
    if !SHELL_SANDBOX_AVAILABLE && used.shell_sandbox == ShellSandboxChoice::Workspace {
        sandbox.note = Some("this system has no sandbox, so commands are refused".to_owned());
    }
    let mut memory = choice_row(
        SettingKey::Memory,
        used.memory.as_str(),
        saved.memory.as_str(),
    );
    if !cfg!(feature = "memory-mnemopi") {
        let mnemopi = MemoryBackendChoice::Mnemopi.as_str();
        memory.choices.retain(|choice| *choice != mnemopi);
    }
    let mut observer = choice_row(
        SettingKey::Observer,
        used.observer.as_str(),
        saved.observer.as_str(),
    );
    if !cfg!(feature = "observer-observational") {
        let observational = ObserverChoice::Observational.as_str();
        observer.choices.retain(|choice| *choice != observational);
    }

    let mut provider = SettingRow::read_only(
        SettingKey::DefaultProvider,
        saved.default_provider.as_deref().unwrap_or("not set"),
    );
    let mut model = SettingRow::read_only(
        SettingKey::DefaultModel,
        saved.default_model.as_deref().unwrap_or("not set"),
    );
    if let Some(live) = &state.active {
        let spec = &live.stack.provider_spec;
        provider.note = Some(format!("in use: {}", spec.provider_name()));
        model.note = Some(format!("in use: {}", spec.model_id));
    }
    let mesh = &state.opts.mesh;

    SettingsSnapshot {
        rows: vec![
            approval,
            sandbox,
            choice_row(
                SettingKey::BrowserPublicSubresources,
                bool_text(used.browser_public_subresources),
                bool_text(saved.browser_public_subresources),
            ),
            choice_row(
                SettingKey::ThinkingEffort,
                state.current_effort.as_str(),
                &saved.thinking_effort,
            ),
            choice_row(
                SettingKey::ExecutionMode,
                state.mode().as_str(),
                saved.mode.as_str(),
            ),
            choice_row(
                SettingKey::ToolPack,
                &used.tools.to_config_text(),
                &saved.tool_pack().to_config_text(),
            ),
            memory,
            observer,
            choice_row(
                SettingKey::SymbolPreset,
                saved.symbol_preset.as_deref().unwrap_or("unicode"),
                saved.symbol_preset.as_deref().unwrap_or("unicode"),
            ),
            choice_row(
                SettingKey::StatusPreset,
                saved.status_preset.as_deref().unwrap_or("default"),
                saved.status_preset.as_deref().unwrap_or("default"),
            ),
            choice_row(
                SettingKey::ViewportMode,
                saved.viewport_mode.as_deref().unwrap_or("fullscreen"),
                saved.viewport_mode.as_deref().unwrap_or("fullscreen"),
            ),
            choice_row(
                SettingKey::VimMode,
                on_off_text(saved.vim_mode),
                on_off_text(saved.vim_mode),
            ),
            choice_row(
                SettingKey::ReadGroupCollapse,
                on_off_text(saved.read_group_collapse),
                on_off_text(saved.read_group_collapse),
            ),
            provider,
            model,
            SettingRow::read_only(
                SettingKey::ConfigPath,
                config_path(state).map_or_else(
                    || format!("not known ({CONFIG_HOME_UNKNOWN})"),
                    |path| path.display().to_string(),
                ),
            ),
            SettingRow::read_only(SettingKey::DeniedTools, none_or_list(&saved.denied_tools)),
            SettingRow::read_only(
                SettingKey::RestrictedPaths,
                none_or_list(&saved.restricted_paths),
            ),
            fixed_row(
                SettingKey::MeshListen,
                saved.mesh_listen.as_deref(),
                mesh.listen.as_deref(),
            ),
            fixed_row(
                SettingKey::MeshControlPlane,
                saved.mesh_control_plane.as_deref(),
                mesh.control_plane.as_deref(),
            ),
            fixed_row(
                SettingKey::MeshNodeName,
                saved.mesh_node_name.as_deref(),
                mesh.node_name.as_deref(),
            ),
        ],
        approval: indicator(state),
        applied_change: state.applied_change,
        problem: state.setting_problem.clone(),
    }
}

/// How the session answers permission requests, for the status bar.
fn indicator(state: &TuiWorkerState) -> ApprovalIndicator {
    if state.opts.auto_approve {
        return ApprovalIndicator::AutoApprove;
    }
    match state.opts.approval_mode(&state.cfg) {
        ApprovalModeChoice::Default => ApprovalIndicator::Default,
        ApprovalModeChoice::PromptAll => ApprovalIndicator::AskAll,
        ApprovalModeChoice::Yolo => ApprovalIndicator::Yolo,
    }
}

/// A setting that the user can change. The row says if its value holds only for this run.
fn choice_row(key: SettingKey, used: &str, saved: &str) -> SettingRow {
    let mut row = SettingRow::editable(key, used);
    if used != saved {
        row.note = Some(format!("only for now, the config has `{saved}`"));
    }
    row
}

/// A setting that is not changed here. The row says if an option of the command line replaces it.
fn fixed_row(key: SettingKey, saved: Option<&str>, option: Option<&str>) -> SettingRow {
    let mut row = SettingRow::read_only(key, saved.unwrap_or("not set"));
    if let Some(option) = option {
        row.note = Some(format!("in this run `{option}`, from the command line"));
    }
    row
}

const fn bool_text(value: bool) -> &'static str {
    if value { "true" } else { "false" }
}

const fn on_off_text(value: bool) -> &'static str {
    if value { "on" } else { "off" }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(number: u64, value: &str) -> SettingChange {
        SettingChange {
            number,
            value: value.to_owned(),
        }
    }

    #[test]
    fn waiting_changes_are_joined_until_another_request_comes() {
        let (request_tx, mut requests) = mpsc::channel(8);
        let setting = |key, number, value| WorkerRequest::ChangeSetting {
            key,
            change: change(number, value),
        };
        let prompt = WorkerRequest::Prompt("hello".to_owned());
        for request in [
            setting(SettingKey::ApprovalMode, 2, "yolo"),
            setting(SettingKey::Memory, 3, "off"),
            prompt.clone(),
            setting(SettingKey::Memory, 4, "local"),
        ] {
            request_tx.try_send(request).unwrap();
        }
        let mut waiting = VecDeque::from([setting(SettingKey::ShellSandbox, 0, "off")]);
        let mut changes = SettingChanges::new(SettingKey::ApprovalMode, change(1, "prompt-all"));
        changes.add_waiting(&mut waiting, &mut requests);
        assert_eq!(waiting, [prompt]);
        assert_eq!(changes.last_number, 3);
        let (values, problems) = changes.check();
        assert_eq!(
            values,
            [
                SettingValue::ApprovalMode(ApprovalModeChoice::Yolo),
                SettingValue::ShellSandbox(ShellSandboxChoice::Off),
                SettingValue::Memory(MemoryBackendChoice::Off),
            ]
        );
        assert_eq!(problems, [] as [String; 0]);
    }
}
