//! Connects the plan and explore mode gate of `middleware-core`.

use std::sync::Arc;

use oms_contracts::{
    ArtifactDigest, ModuleId, ModuleIdentity, ModuleTransport, PublisherId, StoreTrustRootId,
    ToolDescriptor,
};
use oms_memory_local::{PromptPlanner, PromptPlannerConfig};
use oms_middleware_core::{AgentMode, ModeGateMiddleware};
use oms_runtime::SessionCoordinatorBuilder;
use oms_sdk::Middleware;
use oms_store::current_target_triple;

use crate::config::{ExecutionModeChoice, OmsResult};

/// Add the mode gate for `mode` to `builder`. It judges the tools in `active_descriptors` and
/// returns the shared gate handle so [`super::memory::CompositeContributionBlobLoader`] can serve
/// mode and approved-plan contribution blobs via [`ModeGateMiddleware::load_contribution_bytes`].
pub(super) fn connect_mode_gate(
    builder: SessionCoordinatorBuilder,
    mode: ExecutionModeChoice,
    active_descriptors: &[ToolDescriptor],
) -> OmsResult<(SessionCoordinatorBuilder, Arc<ModeGateMiddleware>)> {
    let agent_mode = match mode {
        ExecutionModeChoice::Normal => AgentMode::Normal,
        ExecutionModeChoice::Plan => AgentMode::Plan,
        ExecutionModeChoice::Explore => AgentMode::Prewalk,
    };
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

    let gate = Arc::new(ModeGateMiddleware::new(agent_mode, mw_identity));
    for desc in active_descriptors {
        gate.register_tool_descriptor(desc);
    }

    let mut planner_cfg = PromptPlannerConfig::default();
    planner_cfg.trusted_system_modules.insert(mw_module_id);
    let builder = builder
        .with_planner(PromptPlanner::new(planner_cfg))
        .with_middleware(Arc::clone(&gate) as Arc<dyn Middleware>);
    Ok((builder, gate))
}
