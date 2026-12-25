//! Unified Slot 5 core middleware assembly (`ModeGateMiddleware`, `TtsrRuleEngine`,
//! `PrewalkController`, `GoalController` + `GoalTool`, `LspWritethroughMiddleware`, and
//! `BoardWriteGuardMiddleware`).

#![forbid(unsafe_code)]

use std::{path::Path, sync::Arc};

use oms_contracts::{
    ArtifactDigest, BlobRef, ModuleId, ModuleIdentity, ModuleTransport, PublisherId,
    StoreTrustRootId, ToolDescriptor,
};
use oms_memory_local::{PromptPlanner, PromptPlannerConfig};
use oms_middleware_core::{
    AgentMode, GoalBudgetConfig, GoalController, GoalTool, ModeGateMiddleware, PrewalkConfig,
    PrewalkController, TtsrLimits, TtsrRuleEngine, TtsrRuleSpec,
};
use oms_runtime::SessionCoordinatorBuilder;
use oms_sdk::{Middleware, Tool};
use oms_store::current_target_triple;
use serde::Deserialize;

use crate::config::{ExecutionModeChoice, OmsResult};

/// Container of rendered-blob resolvers for active Slot 5 middlewares so
/// `CompositeContributionBlobLoader` can resolve diagnostic and turf-guard prompt contributions.
#[derive(Default)]
pub(super) struct MiddlewareBlobResolvers {
    #[cfg(feature = "tool-lsp")]
    pub(super) lsp_writethrough: Option<Arc<oms_middleware_core::LspWritethroughMiddleware>>,
    #[cfg(feature = "tool-board")]
    pub(super) board_guard: Option<Arc<oms_middleware_core::BoardWriteGuardMiddleware>>,
}

impl MiddlewareBlobResolvers {
    #[cfg_attr(
        not(any(feature = "tool-lsp", feature = "tool-board")),
        expect(unused_variables, reason = "no rendered-blob middlewares compiled")
    )]
    pub(super) fn resolve(&self, blob_ref: &BlobRef) -> Option<Vec<u8>> {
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

/// Optional TTSR rule file loaded from user config or workspace `.oms/ttsr.toml`.
#[derive(Debug, Default, Deserialize)]
struct TtsrRuleFile {
    #[serde(default)]
    rules: Vec<TtsrRuleSpec>,
}

/// Canonical built-in `ModuleIdentity` for `oms-middleware-core`.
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

/// Load a [`TtsrRuleEngine`] populated from `<data_dir>/ttsr.toml` and (when workspace access is
/// permitted) `<workspace>/.oms/ttsr.toml`. Malformed rule files emit a warning notice rather
/// than crashing session startup.
pub(crate) fn build_ttsr_engine(
    mw_identity: ModuleIdentity,
    data_dir: &Path,
    workspace: Option<&Path>,
    notices: &mut Vec<String>,
) -> Arc<TtsrRuleEngine> {
    let mut engine = TtsrRuleEngine::new(mw_identity, TtsrLimits::default());
    let mut paths = vec![data_dir.join("ttsr.toml")];
    if let Some(ws) = workspace {
        paths.push(ws.join(".oms").join("ttsr.toml"));
    }
    for path in paths {
        if !path.is_file() {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            notices.push(format!(
                "Could not read TTSR rule file `{}`.",
                path.display()
            ));
            continue;
        };
        let parsed: TtsrRuleFile = match toml::from_str(&raw) {
            Ok(file) => file,
            Err(error) => {
                notices.push(format!(
                    "Ignored malformed TTSR rule file `{}`: {error}",
                    path.display()
                ));
                continue;
            }
        };
        for rule in parsed.rules {
            if let Err(error) = engine.add_rule_spec(rule) {
                notices.push(format!(
                    "Ignored invalid TTSR rule in `{}`: {error}",
                    path.display()
                ));
            }
        }
    }
    Arc::new(engine)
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

/// Attach `ModeGateMiddleware`, `TtsrRuleEngine`, optional `PrewalkController`, optional
/// `LspWritethroughMiddleware`, and optional `BoardWriteGuardMiddleware` to `builder`.
#[expect(
    clippy::too_many_arguments,
    reason = "internal assembly helper taking optional companion middleware handles"
)]
pub(super) fn connect_core_middlewares(
    mut builder: SessionCoordinatorBuilder,
    mode: ExecutionModeChoice,
    active_descriptors: &[ToolDescriptor],
    data_dir: &Path,
    workspace: Option<&Path>,
    #[cfg(feature = "tool-lsp")] lsp_writethrough: Option<
        Arc<oms_middleware_core::LspWritethroughMiddleware>,
    >,
    #[cfg(feature = "tool-board")] board_guard: Option<
        Arc<oms_middleware_core::BoardWriteGuardMiddleware>,
    >,
    notices: &mut Vec<String>,
) -> OmsResult<(
    SessionCoordinatorBuilder,
    Arc<ModeGateMiddleware>,
    Arc<TtsrRuleEngine>,
)> {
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

    let ttsr = build_ttsr_engine(mw_identity.clone(), data_dir, workspace, notices);
    builder = builder.with_middleware(Arc::clone(&ttsr) as Arc<dyn Middleware>);

    if mode == ExecutionModeChoice::Prewalk {
        let prewalk = PrewalkController::new(mw_identity, PrewalkConfig::default());
        builder = builder.with_middleware(Arc::new(prewalk) as Arc<dyn Middleware>);
    }

    #[cfg(feature = "tool-lsp")]
    if let Some(lsp_mw) = lsp_writethrough {
        builder = builder.with_middleware(lsp_mw as Arc<dyn Middleware>);
    }
    #[cfg(feature = "tool-board")]
    if let Some(board_mw) = board_guard {
        builder = builder.with_middleware(board_mw as Arc<dyn Middleware>);
    }

    Ok((builder, gate, ttsr))
}
