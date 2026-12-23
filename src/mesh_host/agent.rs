//! What the agents of this process are, and what their subagents get from them.

use std::sync::Arc;

use oms_kernel::AuthorityLayers;
use oms_mesh::{
    address::MemberId, caps::MeshCap, channels::ChannelBus, error::MeshError, identity::NodeId,
    roster::MemberRecord,
};
use oms_runtime::DenyAllApprovalChannel;
use oms_sdk::TrustedApprovalChannel;

use super::{approvals::NamedApprovals, authority};
use crate::{
    config::{ApprovalModeChoice, MemoryBackendChoice, OmsNextConfig, ToolPackPreset},
    mesh_options::MeshOptions,
    providers::{choose_model, resolve_active_provider_spec_with_effort},
    runtime_stack::{RuntimeLaunchOptions, workspace_handle},
    tools::has_tool_pack,
};

/// Most subagents of each other: the main agent starts one, that one the next, and so on.
const MAX_DEPTH: usize = 3;

/// An agent of this process, with everything that its subagents get a part of.
#[derive(Clone)]
pub(crate) struct Agent {
    pub(crate) cfg: OmsNextConfig,
    /// The options that its session was started with.
    pub(crate) opts: RuntimeLaunchOptions,
    /// The provider in use, by the name that selects it.
    pub(crate) provider: &'static str,
    pub(crate) authority: AuthorityLayers,
    /// Where the main agent asks.
    pub(crate) approvals: Arc<dyn TrustedApprovalChannel>,
    /// The number of the session of the main agent.
    #[cfg(feature = "tool-board")]
    pub(crate) main_session: u64,
    /// How many agents have started each other above this one.
    pub(crate) depth: usize,
    /// The node of whoever has started it, if that is another one.
    pub(crate) guest_of: Option<NodeId>,
}

impl Agent {
    pub(super) fn tool_pack(&self) -> ToolPackPreset {
        self.opts
            .tools_override
            .clone()
            .unwrap_or_else(|| self.cfg.tool_pack())
    }

    pub(super) fn has_board(&self) -> bool {
        board_is_allowed(
            &self.tool_pack(),
            &self.cfg.denied_tools,
            self.authority.effective().flags.fs_write,
        )
    }

    /// Whether the member with this record, which is this agent, can start subagents.
    pub(super) fn can_start_subagents(&self, record: &MemberRecord) -> bool {
        record.capabilities.contains(MeshCap::SPAWN_WORKER)
            && self.depth < MAX_DEPTH
            && self.authority.effective().flags.delegate
    }

    /// The agent that `record` describes, which this one or somebody on another node has started.
    ///
    /// Fails if it could not run, so that whoever starts it learns that at once.
    pub(super) fn subagent(&self, record: &MemberRecord) -> Result<Self, MeshError> {
        let depth = self.depth.saturating_add(1);
        if depth > MAX_DEPTH {
            return Err(MeshError::LimitReached {
                what: "levels of subagents",
                limit: MAX_DEPTH,
            });
        }
        let guest_of = record
            .spawned_by
            .as_ref()
            .map(|starter| starter.node)
            .filter(|node| *node != record.node_id);
        let mut agent = Self {
            depth,
            guest_of,
            opts: RuntimeLaunchOptions {
                session_id: None,
                branch_id: None,
                require_existing_session: false,
                // The board remembers what matters. What a subagent talks about is nothing that
                // the user wants to have remembered.
                memory_override: Some(MemoryBackendChoice::Off),
                goal_override: None,
                mesh: MeshOptions::default(),
                ..self.opts.clone()
            },
            ..self.clone()
        };
        let authority = if guest_of.is_some() {
            agent.become_guest();
            let workspace = workspace_handle().map_err(|error| invalid("workspace", error))?;
            authority::for_guest(&self.authority, &workspace)
        } else {
            // A language server gets a part of the rights of the agent that uses it.
            let passes_on = (record.capabilities.contains(MeshCap::SPAWN_WORKER)
                && depth < MAX_DEPTH)
                || has_tool_pack(&agent.tool_pack(), "lsp");
            authority::for_subagent(&self.authority, passes_on)
        };
        agent.authority = authority.map_err(|error| {
            invalid(
                "member",
                format!("whoever starts it cannot pass rights on: {error}"),
            )
        })?;
        agent.choose_model(record)?;
        Ok(agent)
    }

    /// A subagent of somebody on another machine only reads, and asks before anything else. If
    /// nobody is asked here, the answer is no.
    fn become_guest(&mut self) {
        let pack = self.tool_pack();
        let kept: Vec<String> = ["files", "mesh"]
            .into_iter()
            .filter(|name| has_tool_pack(&pack, name))
            .map(str::to_owned)
            .collect();
        self.opts.tools_override = Some(if kept.is_empty() {
            ToolPackPreset::None
        } else {
            ToolPackPreset::Custom(kept)
        });
        self.opts.explicit_store_modules = Vec::new();
        if self.opts.auto_approve {
            self.opts.auto_approve = false;
            self.approvals = Arc::new(DenyAllApprovalChannel::default());
        }
        let mode = self.opts.approval_mode(&self.cfg);
        self.opts.approval_mode_override = Some(match mode {
            ApprovalModeChoice::Yolo => ApprovalModeChoice::Default,
            ApprovalModeChoice::Default | ApprovalModeChoice::PromptAll => mode,
        });
    }

    /// Use the model that `record` asks for, or else the one of whoever starts the subagent.
    fn choose_model(&mut self, record: &MemberRecord) -> Result<(), MeshError> {
        if let Some(model) = record.model.as_ref().filter(|model| !model.is_empty()) {
            choose_model(
                &mut self.cfg,
                &mut self.opts,
                model.as_str(),
                Some(self.provider),
            )
            .map_err(|problem| invalid("model", problem))?;
        }
        let spec = resolve_active_provider_spec_with_effort(
            &self.cfg,
            self.opts.provider_override.as_deref(),
            self.opts.model_override.as_deref(),
            self.opts.endpoint_override.as_deref(),
            self.opts.thinking_effort_override.as_deref(),
            self.opts.agent_dir(&self.cfg),
        )
        .map_err(|problem| invalid("model", problem))?;
        self.provider = spec.provider_name();
        Ok(())
    }

    /// Where this agent asks before it uses a tool, if it is the subagent `name`.
    pub(super) fn named_approvals(&self, bus: &ChannelBus, name: &MemberId) -> NamedApprovals {
        let who = match self.guest_of {
            Some(node) => format!("Subagent {name} for the node {}", node_name(bus, node)),
            None => format!("Subagent {name}"),
        };
        NamedApprovals::new(Arc::clone(&self.approvals), who)
    }
}

/// The name of another node, or the start of its ID if it is not connected.
fn node_name(bus: &ChannelBus, node: NodeId) -> String {
    bus.nodes()
        .into_iter()
        .find(|(id, ..)| *id == node)
        .map_or_else(|| node.short(), |(_, name, _)| name.to_string())
}

fn board_is_allowed(pack: &ToolPackPreset, denied_tools: &[String], can_write: bool) -> bool {
    has_tool_pack(pack, "board")
        && !denied_tools
            .iter()
            .any(|tool| tool.eq_ignore_ascii_case("board"))
        && can_write
}

fn invalid(what: &'static str, reason: String) -> MeshError {
    MeshError::Invalid { what, reason }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denied_or_read_only_agents_do_not_receive_board_memory() {
        let pack = ToolPackPreset::Standard;
        assert!(board_is_allowed(&pack, &[], true));
        assert!(!board_is_allowed(&pack, &["board".to_owned()], true));
        assert!(!board_is_allowed(&pack, &[], false));
        assert!(!board_is_allowed(&ToolPackPreset::None, &[], true));
    }
}
