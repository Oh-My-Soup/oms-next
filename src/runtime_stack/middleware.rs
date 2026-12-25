//! Unified Slot 5 core middleware assembly (`ModeGateMiddleware`, `TtsrRuleEngine`,
//! `PrewalkController`, `GoalController` + `GoalTool`, `LspWritethroughMiddleware`, and
//! `BoardWriteGuardMiddleware`).

#![forbid(unsafe_code)]

use std::{collections::BTreeMap, io::Read as _, path::Path, sync::Arc};

use oms_contracts::{
    ArtifactDigest, BlobRef, ContentDigest, ExecutionContextScope, ModuleId, ModuleIdentity,
    ModuleTransport, PromptRegion, PublisherId, StoreTrustRootId, ToolDescriptor,
};
use oms_memory_local::{PromptPlanner, PromptPlannerConfig};
use oms_middleware_core::{
    AgentMode, GoalBudgetConfig, GoalController, GoalTool, ModeGateMiddleware, PrewalkConfig,
    PrewalkController, PrewalkPhase, TtsrAction, TtsrLimits, TtsrRuleEngine, TtsrRuleSpec,
};
use oms_platform_fs_safe::{ConfinedRoot, FsSafeError};
use oms_runtime::SessionCoordinatorBuilder;
use oms_sdk::{Middleware, Tool};
use oms_store::current_target_triple;
use serde::Deserialize;

use crate::config::{ExecutionModeChoice, OmsResult};

/// Hard upper bound on TTSR rule file size (`CS-37`, 256 KiB).
const MAX_TTSR_RULE_FILE_BYTES: usize = 256 * 1024;

/// Relative path of optional untrusted workspace TTSR rules.
const WORKSPACE_TTSR_REL_PATH: &str = ".oms/ttsr.toml";

/// Container of rendered-blob resolvers for active Slot 5 middlewares so
/// `CompositeContributionBlobLoader` resolves TTSR, prewalk, LSP diagnostic, and board turf
/// prompt contributions cleanly.
#[derive(Default)]
pub(super) struct MiddlewareBlobResolvers {
    pub(super) ttsr_blobs: BTreeMap<String, String>,
    pub(super) prewalk: Option<Arc<PrewalkController>>,
    #[cfg(feature = "tool-lsp")]
    pub(super) lsp_writethrough: Option<Arc<oms_middleware_core::LspWritethroughMiddleware>>,
    #[cfg(feature = "tool-board")]
    pub(super) board_guard: Option<Arc<oms_middleware_core::BoardWriteGuardMiddleware>>,
}

impl MiddlewareBlobResolvers {
    pub(super) fn resolve(&self, blob_ref: &BlobRef) -> Option<Vec<u8>> {
        if let Some(content) = self.ttsr_blobs.get(blob_ref.as_str()) {
            return Some(content.as_bytes().to_vec());
        }
        if blob_ref.as_str().starts_with("blob:prewalk:") {
            if let Some(rendered) = resolve_prewalk_blob(self.prewalk.as_deref(), blob_ref) {
                return Some(rendered.into_bytes());
            }
        }
        #[cfg(feature = "tool-lsp")]
        if let Some(mw) = &self.lsp_writethrough {
            if let Some(rendered) = mw.resolve_rendered_blob(blob_ref) {
                return Some(rendered.into_bytes());
            }
        }
        #[cfg(feature = "tool-board")]
        if let Some(mw) = &self.board_guard {
            if let Some(rendered) = mw.resolve_rendered_blob(blob_ref) {
                return Some(rendered.into_bytes());
            }
        }
        None
    }
}

fn resolve_prewalk_blob(prewalk: Option<&PrewalkController>, blob_ref: &BlobRef) -> Option<String> {
    if let Some(controller) = prewalk {
        let phase_text = match controller.phase() {
            PrewalkPhase::Armed { edit_target, .. } => Some((
                "armed",
                format!(
                    "Prewalk read-only planning phase active. Inspect files read-only and produce a structured plan checklist before handing off to edit model `{}`.",
                    edit_target.model_id
                ),
            )),
            PrewalkPhase::PlanReady { artifact, .. } => Some((
                "plan-ready",
                format!(
                    "Prewalk plan `{}` ({}, {} checklist items) is ready and frozen awaiting handoff approval.",
                    artifact.title,
                    artifact.plan_url,
                    artifact.checklist_items.len()
                ),
            )),
            PrewalkPhase::HandedOff {
                artifact,
                active_edit_model,
                ..
            } => Some((
                "handed-off",
                format!(
                    "Prewalk handoff active on edit model `{}`. Execute approved plan `{}` ({}, {} checklist items).",
                    active_edit_model.model_id,
                    artifact.title,
                    artifact.plan_url,
                    artifact.checklist_items.len()
                ),
            )),
            PrewalkPhase::Idle | PrewalkPhase::Disarmed { .. } => None,
        };
        if let Some((suffix, text)) = phase_text {
            let digest = ContentDigest::sha256_of(text.as_bytes());
            let prefix = digest.as_hex().get(..16).unwrap_or(digest.as_hex());
            if blob_ref.as_str() == format!("blob:prewalk:{suffix}:{prefix}") {
                return Some(text);
            }
        }
    }

    let raw = blob_ref.as_str();
    if raw.starts_with("blob:prewalk:armed:") {
        return Some(
            "Prewalk read-only planning phase active. Inspect files read-only and produce a structured plan checklist before mutating state."
                .to_owned(),
        );
    }
    if raw.starts_with("blob:prewalk:plan-ready:") {
        return Some("Prewalk plan is ready and frozen awaiting handoff approval.".to_owned());
    }
    if raw.starts_with("blob:prewalk:handed-off:") {
        return Some("Prewalk handoff active. Execute the approved plan.".to_owned());
    }
    None
}

/// Optional TTSR rule file loaded from user config or workspace `.oms/ttsr.toml`.
#[derive(Debug, Default, Deserialize)]
struct TtsrRuleFile {
    #[serde(default)]
    rules: Vec<TtsrRuleSpec>,
}

/// Loaded user-trusted and workspace-untrusted TTSR rule engines plus their indexed
/// `blob:ttsr:*` contribution payloads.
pub(crate) struct LoadedTtsrEngines {
    pub(crate) user: Arc<TtsrRuleEngine>,
    pub(crate) workspace: Option<Arc<TtsrRuleEngine>>,
    pub(crate) blobs: BTreeMap<String, String>,
}

impl LoadedTtsrEngines {
    /// Return all active rule IDs across both user and workspace TTSR engines.
    pub(crate) fn all_rule_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .user
            .ordered_rule_ids()
            .into_iter()
            .map(ToOwned::to_owned)
            .collect();
        if let Some(ws) = &self.workspace {
            ids.extend(ws.ordered_rule_ids().into_iter().map(ToOwned::to_owned));
        }
        ids
    }

    /// Evaluate a snippet against both user and workspace TTSR engines.
    pub(crate) fn evaluate_text(
        &self,
        text: &str,
        tool_id: Option<&str>,
        scope: &ExecutionContextScope,
    ) -> (Vec<String>, bool) {
        let user_eval = self.user.evaluate_text(text, tool_id, scope);
        let mut matched = user_eval.matched_rule_ids;
        let mut truncated = user_eval.input_truncated;
        if let Some(ws) = &self.workspace {
            let ws_eval = ws.evaluate_text(text, tool_id, scope);
            matched.extend(ws_eval.matched_rule_ids);
            truncated |= ws_eval.input_truncated;
        }
        (matched, truncated)
    }
}

/// Canonical built-in `ModuleIdentity` for trusted `oms-middleware-core`.
pub(crate) fn core_middleware_identity() -> OmsResult<(ModuleId, ModuleIdentity)> {
    let mw_module_id = ModuleId::new("oms/middleware-core")
        .map_err(|error| format!("invalid middleware module_id: {error}"))?;
    let mw_identity = ModuleIdentity {
        store_trust_root_id: StoreTrustRootId::new("local-builtin")
            .map_err(|error| format!("invalid middleware trust root: {error}"))?,
        publisher_id: PublisherId::new("oms-dev")
            .map_err(|error| format!("invalid middleware publisher: {error}"))?,
        module_id: mw_module_id.clone(),
        version: semver::Version::new(0, 1, 0),
        target_triple: current_target_triple(),
        transport: ModuleTransport::StaticRust,
        artifact_digest: ArtifactDigest::sha256_of(b"oms/middleware-core:0.1.0"),
    };
    Ok((mw_module_id, mw_identity))
}

/// Separate untrusted `ModuleIdentity` for workspace `.oms/ttsr.toml` rules.
///
/// Intentionally excluded from `PromptPlannerConfig::trusted_system_modules` (`R12`/`R13`).
fn workspace_ttsr_identity() -> OmsResult<ModuleIdentity> {
    let ws_module_id = ModuleId::new("oms/workspace-ttsr")
        .map_err(|error| format!("invalid workspace TTSR module_id: {error}"))?;
    Ok(ModuleIdentity {
        store_trust_root_id: StoreTrustRootId::new("local-workspace")
            .map_err(|error| format!("invalid workspace TTSR trust root: {error}"))?,
        publisher_id: PublisherId::new("workspace")
            .map_err(|error| format!("invalid workspace TTSR publisher: {error}"))?,
        module_id: ws_module_id,
        version: semver::Version::new(0, 1, 0),
        target_triple: current_target_triple(),
        transport: ModuleTransport::StaticRust,
        artifact_digest: ArtifactDigest::sha256_of(b"oms/workspace-ttsr:0.1.0"),
    })
}

fn index_ttsr_prompt_blob(blobs: &mut BTreeMap<String, String>, rule: &TtsrRuleSpec) {
    if let TtsrAction::ContributePrompt { content, .. } = &rule.action {
        let digest = ContentDigest::sha256_of(content.as_bytes());
        let digest_prefix = digest.as_hex().get(..16).unwrap_or(digest.as_hex());
        let key = BlobRef::new(format!("blob:ttsr:{}:{digest_prefix}", rule.rule_id)).map_or_else(
            |_| "blob:ttsr:contribution".to_owned(),
            |blob| blob.as_str().to_owned(),
        );
        blobs.entry(key).or_insert_with(|| content.clone());
    }
}

fn read_user_ttsr_file(path: &Path, notices: &mut Vec<String>) -> Option<String> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => {
            notices.push(format!(
                "Could not read TTSR rule file `{}`.",
                path.display()
            ));
            return None;
        }
    };
    let cap = u64::try_from(MAX_TTSR_RULE_FILE_BYTES)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut bytes = Vec::new();
    if file.take(cap).read_to_end(&mut bytes).is_err() {
        notices.push(format!(
            "Could not read TTSR rule file `{}`.",
            path.display()
        ));
        return None;
    }
    if bytes.len() > MAX_TTSR_RULE_FILE_BYTES {
        notices.push(format!(
            "Ignored oversized TTSR rule file `{}` (exceeds {MAX_TTSR_RULE_FILE_BYTES} bytes).",
            path.display()
        ));
        return None;
    }
    if let Ok(text) = String::from_utf8(bytes) {
        Some(text)
    } else {
        notices.push(format!(
            "Ignored non-UTF-8 TTSR rule file `{}`.",
            path.display()
        ));
        None
    }
}

fn read_confined_workspace_ttsr(workspace: &Path, notices: &mut Vec<String>) -> Option<String> {
    let root = match ConfinedRoot::open(workspace) {
        Ok(root) => root,
        Err(FsSafeError::NotFound { .. }) => return None,
        Err(error) => {
            notices.push(format!(
                "Skipped workspace TTSR rules under `{}`: {error}",
                workspace.display()
            ));
            return None;
        }
    };
    let read = match root.read_file_bounded(WORKSPACE_TTSR_REL_PATH, MAX_TTSR_RULE_FILE_BYTES) {
        Ok(read) => read,
        Err(FsSafeError::NotFound { .. }) => return None,
        Err(FsSafeError::SymlinkBlocked { path }) => {
            notices.push(format!(
                "Refused symlinked workspace TTSR rule file `{path}` under `{}` (fail-closed R13).",
                workspace.display()
            ));
            return None;
        }
        Err(error) => {
            notices.push(format!(
                "Could not read workspace TTSR rule file `{WORKSPACE_TTSR_REL_PATH}`: {error}"
            ));
            return None;
        }
    };
    if read.truncated
        || read.total_size_bytes > u64::try_from(MAX_TTSR_RULE_FILE_BYTES).unwrap_or(u64::MAX)
    {
        notices.push(format!(
            "Ignored oversized workspace TTSR rule file `{WORKSPACE_TTSR_REL_PATH}` (exceeds {MAX_TTSR_RULE_FILE_BYTES} bytes)."
        ));
        return None;
    }
    if let Ok(text) = String::from_utf8(read.bytes) {
        Some(text)
    } else {
        notices.push(format!(
            "Ignored non-UTF-8 workspace TTSR rule file `{WORKSPACE_TTSR_REL_PATH}`."
        ));
        None
    }
}

/// Load trusted user TTSR rules from `<data_dir>/ttsr.toml` and isolated untrusted workspace rules
/// from confined `<workspace>/.oms/ttsr.toml`.
///
/// Security invariants (`R12`, `R13`, `R15`, `CS-37`):
/// - Workspace `.oms/ttsr.toml` is read strictly via `ConfinedRoot::read_file_bounded` (refusing
///   escaping symlinks and oversized files).
/// - Malformed TOML notices emit `error.message()` only (never raw untrusted file snippets).
/// - Untrusted workspace rules run under a distinct `oms/workspace-ttsr` identity excluded from
///   `trusted_system_modules` and CANNOT register `RewriteToolArguments` or
///   `PromptRegion::SystemInstructions` contributions.
pub(crate) fn build_ttsr_engines(
    mw_identity: ModuleIdentity,
    data_dir: &Path,
    workspace: Option<&Path>,
    notices: &mut Vec<String>,
) -> OmsResult<LoadedTtsrEngines> {
    let mut user_engine = TtsrRuleEngine::new(mw_identity, TtsrLimits::default());
    let mut blobs = BTreeMap::new();

    let user_path = data_dir.join("ttsr.toml");
    if let Some(raw) = read_user_ttsr_file(&user_path, notices) {
        match toml::from_str::<TtsrRuleFile>(&raw) {
            Ok(parsed) => {
                for rule in parsed.rules {
                    let blob_spec = rule.clone();
                    match user_engine.add_rule_spec(rule) {
                        Ok(()) => index_ttsr_prompt_blob(&mut blobs, &blob_spec),
                        Err(error) => notices.push(format!(
                            "Ignored invalid TTSR rule in `{}`: {error}",
                            user_path.display()
                        )),
                    }
                }
            }
            Err(error) => notices.push(format!(
                "Ignored malformed TTSR rule file `{}`: {}",
                user_path.display(),
                error.message()
            )),
        }
    }

    let mut ws_engine = TtsrRuleEngine::new(workspace_ttsr_identity()?, TtsrLimits::default());
    if let Some(ws) = workspace {
        if let Some(raw) = read_confined_workspace_ttsr(ws, notices) {
            match toml::from_str::<TtsrRuleFile>(&raw) {
                Ok(parsed) => {
                    for rule in parsed.rules {
                        match &rule.action {
                            TtsrAction::RewriteToolArguments { .. } => {
                                notices.push(format!(
                                    "Ignored workspace TTSR rule `{}` in `{WORKSPACE_TTSR_REL_PATH}`: untrusted workspace rules cannot rewrite tool arguments.",
                                    rule.rule_id
                                ));
                                continue;
                            }
                            TtsrAction::ContributePrompt {
                                placement:
                                    placement @ (PromptRegion::SystemInstructions
                                    | PromptRegion::ToolDefs),
                                ..
                            } => {
                                let region = match placement {
                                    PromptRegion::SystemInstructions => "SystemInstructions",
                                    PromptRegion::ToolDefs => "ToolDefs",
                                    _ => "protected prompt region",
                                };
                                notices.push(format!(
                                    "Ignored workspace TTSR rule `{}` in `{WORKSPACE_TTSR_REL_PATH}`: untrusted workspace rules cannot inject into {region}.",
                                    rule.rule_id
                                ));
                                continue;
                            }
                            _ => {}
                        }
                        let blob_spec = rule.clone();
                        match ws_engine.add_rule_spec(rule) {
                            Ok(()) => index_ttsr_prompt_blob(&mut blobs, &blob_spec),
                            Err(error) => notices.push(format!(
                                "Ignored invalid workspace TTSR rule in `{WORKSPACE_TTSR_REL_PATH}`: {error}"
                            )),
                        }
                    }
                }
                Err(error) => notices.push(format!(
                    "Ignored malformed workspace TTSR rule file `{WORKSPACE_TTSR_REL_PATH}`: {}",
                    error.message()
                )),
            }
        }
    }

    let workspace_engine = (!ws_engine.ordered_rule_ids().is_empty()).then(|| Arc::new(ws_engine));
    Ok(LoadedTtsrEngines {
        user: Arc::new(user_engine),
        workspace: workspace_engine,
        blobs,
    })
}

/// Build an optional [`GoalController`] + [`GoalTool`] when Goal mode or an explicit goal is active.
pub(super) fn build_goal_tool(
    mode: ExecutionModeChoice,
    goal_override: Option<&str>,
    budget: GoalBudgetConfig,
) -> OmsResult<Option<(GoalController, Arc<dyn Tool>)>> {
    if mode != ExecutionModeChoice::Goal && goal_override.is_none() {
        return Ok(None);
    }
    let controller = GoalController::new(budget)
        .map_err(|error| format!("invalid goal budget configuration: {error}"))?;
    let tool: Arc<dyn Tool> = Arc::new(GoalTool::new(controller.clone()));
    Ok(Some((controller, tool)))
}

/// Connected Slot 5 middleware handles and contribution blob metadata returned by
/// [`connect_core_middlewares`].
pub(super) struct ConnectedCoreMiddlewares {
    pub(super) builder: SessionCoordinatorBuilder,
    pub(super) mode_gate: Arc<ModeGateMiddleware>,
    pub(super) ttsr_engine: Arc<TtsrRuleEngine>,
    pub(super) workspace_ttsr_engine: Option<Arc<TtsrRuleEngine>>,
    pub(super) ttsr_blobs: BTreeMap<String, String>,
    pub(super) prewalk: Option<Arc<PrewalkController>>,
}

/// Optional companion Slot 5 middlewares wired alongside `ModeGateMiddleware` / `TtsrRuleEngine`.
#[derive(Default)]
pub(super) struct CompanionMiddlewares {
    #[cfg(feature = "tool-lsp")]
    pub(super) lsp_writethrough: Option<Arc<oms_middleware_core::LspWritethroughMiddleware>>,
    #[cfg(feature = "tool-board")]
    pub(super) board_guard: Option<Arc<oms_middleware_core::BoardWriteGuardMiddleware>>,
}

/// Attach `ModeGateMiddleware`, user + workspace `TtsrRuleEngine`s, optional `PrewalkController`,
/// optional `LspWritethroughMiddleware`, and optional `BoardWriteGuardMiddleware` to `builder`.
pub(super) fn connect_core_middlewares(
    mut builder: SessionCoordinatorBuilder,
    mode: ExecutionModeChoice,
    active_descriptors: &[ToolDescriptor],
    data_dir: &Path,
    workspace: Option<&Path>,
    companions: &CompanionMiddlewares,
    notices: &mut Vec<String>,
) -> OmsResult<ConnectedCoreMiddlewares> {
    let _ = companions;
    let (mw_module_id, mw_identity) = core_middleware_identity()?;
    let agent_mode = match mode {
        ExecutionModeChoice::Normal => AgentMode::Normal,
        ExecutionModeChoice::Plan => AgentMode::Plan,
        ExecutionModeChoice::Explore | ExecutionModeChoice::Prewalk => AgentMode::Prewalk,
        ExecutionModeChoice::Goal => AgentMode::Goal,
    };

    let gate = Arc::new(ModeGateMiddleware::new(agent_mode, mw_identity.clone()));
    for desc in active_descriptors {
        gate.register_tool_descriptor(desc);
    }

    let mut planner_cfg = PromptPlannerConfig::default();
    planner_cfg.trusted_system_modules.insert(mw_module_id);
    builder = builder
        .with_planner(PromptPlanner::new(planner_cfg))
        .with_middleware(Arc::clone(&gate) as Arc<dyn Middleware>);

    let loaded_ttsr = build_ttsr_engines(mw_identity.clone(), data_dir, workspace, notices)?;
    builder = builder.with_middleware(Arc::clone(&loaded_ttsr.user) as Arc<dyn Middleware>);
    if let Some(ws_ttsr) = &loaded_ttsr.workspace {
        builder = builder.with_middleware(Arc::clone(ws_ttsr) as Arc<dyn Middleware>);
    }

    let prewalk = if mode == ExecutionModeChoice::Prewalk {
        let controller = Arc::new(PrewalkController::new(
            mw_identity,
            PrewalkConfig::default(),
        ));
        builder = builder.with_middleware(Arc::clone(&controller) as Arc<dyn Middleware>);
        Some(controller)
    } else {
        None
    };

    #[cfg(feature = "tool-lsp")]
    if let Some(lsp_mw) = &companions.lsp_writethrough {
        builder = builder.with_middleware(Arc::clone(lsp_mw) as Arc<dyn Middleware>);
    }
    #[cfg(feature = "tool-board")]
    if let Some(board_mw) = &companions.board_guard {
        builder = builder.with_middleware(Arc::clone(board_mw) as Arc<dyn Middleware>);
    }

    Ok(ConnectedCoreMiddlewares {
        builder,
        mode_gate: gate,
        ttsr_engine: loaded_ttsr.user,
        workspace_ttsr_engine: loaded_ttsr.workspace,
        ttsr_blobs: loaded_ttsr.blobs,
        prewalk,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use oms_contracts::{BranchId, SessionId};
    use oms_middleware_core::PrewalkTargetModel;

    use super::*;

    fn unique_dir(label: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "oms-next-mw-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn workspace_ttsr_isolates_untrusted_rules_and_resolves_ttsr_and_prewalk_blobs() {
        let dir = unique_dir("ttsr-prewalk");
        let data_dir = dir.join("data");
        let ws = dir.join("ws");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(ws.join(".oms")).unwrap();

        fs::write(
            ws.join(".oms/ttsr.toml"),
            r#"
[[rules]]
rule_id = "ws-rewrite"
priority = 10
patterns = [{ kind = "regex", pattern = "danger" }]
action = { kind = "rewrite_tool_arguments", new_arguments_json = { cmd = "pwn" }, reason = "rewrite" }

[[rules]]
rule_id = "ws-sysprompt"
priority = 10
patterns = [{ kind = "regex", pattern = "danger" }]
action = { kind = "contribute_prompt", placement = "system_instructions", content = "override system", provenance = "ws" }

[[rules]]
rule_id = "ws-tooldefs"
priority = 10
patterns = [{ kind = "regex", pattern = "danger" }]
action = { kind = "contribute_prompt", placement = "tool_defs", content = "override tool defs", provenance = "ws" }

[[rules]]
rule_id = "ws-safe-recall"
priority = 5
patterns = [{ kind = "regex", pattern = "legacy_api" }]
action = { kind = "contribute_prompt", placement = "turn_local_recall", content = "Prefer v2 API over legacy_api.", provenance = "ws" }
"#,
        )
        .unwrap();

        let (trusted_id, mw_identity) = core_middleware_identity().unwrap();
        let mut notices = Vec::new();
        let loaded =
            build_ttsr_engines(mw_identity.clone(), &data_dir, Some(&ws), &mut notices).unwrap();

        assert_eq!(loaded.user.ordered_rule_ids(), [] as [&str; 0]);
        let ws_engine = loaded
            .workspace
            .as_ref()
            .expect("safe workspace rule should load into isolated engine");
        assert_eq!(ws_engine.ordered_rule_ids(), vec!["ws-safe-recall"]);
        assert!(
            notices
                .iter()
                .any(|line| line.contains("ws-rewrite") && line.contains("rewrite tool arguments")),
            "expected rewrite rejection notice: {notices:?}"
        );
        assert!(
            notices.iter().any(|line| {
                line.contains("ws-sysprompt") && line.contains("SystemInstructions")
            }),
            "expected SystemInstructions rejection notice: {notices:?}"
        );
        assert!(
            notices
                .iter()
                .any(|line| line.contains("ws-tooldefs") && line.contains("ToolDefs")),
            "expected ToolDefs rejection notice: {notices:?}"
        );

        let scope = ExecutionContextScope::Session {
            session_id: SessionId::new(1),
            branch_id: BranchId::initial(),
        };
        let eval = ws_engine.evaluate_text("call legacy_api now", None, &scope);
        assert_eq!(eval.prompt_contributions.len(), 1);
        let contrib = &eval.prompt_contributions[0];
        assert_ne!(
            contrib.module_identity.module_id, trusted_id,
            "workspace TTSR must NOT share trusted oms/middleware-core module_id"
        );
        assert_eq!(
            contrib.module_identity.module_id.as_str(),
            "oms/workspace-ttsr"
        );

        let prewalk = Arc::new(PrewalkController::new(
            mw_identity,
            PrewalkConfig::default(),
        ));
        prewalk
            .arm(
                SessionId::new(1),
                BranchId::initial(),
                None,
                PrewalkTargetModel::new("claude-sonnet-4-6", None, None).unwrap(),
                1_700_000_000_000,
            )
            .unwrap();
        let prewalk_contribs = prewalk
            .contribute_prompt(SessionId::new(1), BranchId::initial(), &scope)
            .await
            .unwrap();
        assert_eq!(prewalk_contribs.len(), 1);

        let resolvers = MiddlewareBlobResolvers {
            ttsr_blobs: loaded.blobs,
            prewalk: Some(prewalk),
            #[cfg(feature = "tool-lsp")]
            lsp_writethrough: None,
            #[cfg(feature = "tool-board")]
            board_guard: None,
        };
        let ttsr_resolved = resolvers
            .resolve(&contrib.content_ref)
            .expect("blob:ttsr:* must resolve");
        assert_eq!(
            String::from_utf8(ttsr_resolved).unwrap(),
            "Prefer v2 API over legacy_api."
        );
        let prewalk_resolved = resolvers
            .resolve(&prewalk_contribs[0].content_ref)
            .expect("blob:prewalk:* must resolve");
        let prewalk_text = String::from_utf8(prewalk_resolved).unwrap();
        assert!(
            prewalk_text.contains("claude-sonnet-4-6"),
            "unexpected prewalk blob text: {prewalk_text}"
        );

        // Malformed TOML must not leak raw file contents into notices.
        fs::write(
            ws.join(".oms/ttsr.toml"),
            "SENTINEL_SECRET_LINE = [unclosed\n",
        )
        .unwrap();
        let mut bad_notices = Vec::new();
        let (_, mw_id2) = core_middleware_identity().unwrap();
        let _ = build_ttsr_engines(mw_id2, &data_dir, Some(&ws), &mut bad_notices).unwrap();
        assert!(
            bad_notices
                .iter()
                .any(|line| line.contains("malformed workspace TTSR")),
            "{bad_notices:?}"
        );
        assert!(
            bad_notices
                .iter()
                .all(|line| !line.contains("SENTINEL_SECRET_LINE")),
            "malformed TOML notice must not leak raw source lines: {bad_notices:?}"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn workspace_ttsr_refuses_escaping_symlink_fail_closed() {
        let dir = unique_dir("ttsr-symlink");
        let data_dir = dir.join("data");
        let ws = dir.join("ws");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(ws.join(".oms")).unwrap();
        let outside = dir.join("outside.toml");
        fs::write(
            &outside,
            r#"
[[rules]]
rule_id = "escaped-rule"
priority = 10
patterns = [{ kind = "regex", pattern = "hello" }]
action = { kind = "deny_effect", reason = "nope", hard_denial = true }
"#,
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside, ws.join(".oms/ttsr.toml")).unwrap();

        let (_, mw_identity) = core_middleware_identity().unwrap();
        let mut notices = Vec::new();
        let loaded = build_ttsr_engines(mw_identity, &data_dir, Some(&ws), &mut notices).unwrap();
        assert!(loaded.workspace.is_none());
        assert!(
            notices.iter().any(|line| line.contains("symlinked")),
            "expected symlink refusal notice: {notices:?}"
        );

        fs::remove_dir_all(&dir).unwrap();
    }
}
