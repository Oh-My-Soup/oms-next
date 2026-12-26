//! Whose session a runtime is for: the agent that the user talks to, or one of its subagents.

#[cfg(feature = "tool-board")]
use std::path::Path;

#[cfg(feature = "tool-board")]
use oms_contracts::SessionId;

#[cfg(feature = "mesh")]
use super::swarm_connection::SubagentSession;
#[cfg(feature = "mesh")]
pub(crate) use crate::mesh_host::MeshKeeper;
#[cfg(feature = "tool-board")]
use crate::{
    config::{OmsResult, ToolPackPreset},
    tools::{BoardIdentity, has_tool_pack},
};

/// Without the module `mesh` there is no swarm that somebody has to keep.
#[cfg(not(feature = "mesh"))]
#[derive(Debug, Default)]
pub(crate) struct MeshKeeper {}

#[cfg(all(feature = "frontend-tui", not(feature = "mesh")))]
impl MeshKeeper {
    pub(crate) const fn from_environment() -> Self {
        Self {}
    }
}

/// The program in which the user talks to the main agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Client {
    #[cfg(feature = "frontend-tui")]
    TerminalUi,
    /// It ends after one turn.
    SingleTurn,
    #[cfg(any(feature = "frontend-acp", feature = "frontend-rpc"))]
    Ide,
}

/// Whose session a runtime is for.
#[derive(Clone, Copy)]
#[cfg_attr(
    not(feature = "mesh"),
    expect(dead_code, reason = "only a swarm depends on the program")
)]
pub(crate) enum StackRole<'a> {
    /// The agent that the user talks to.
    Main(&'a MeshKeeper, Client),
    /// An agent that another one has started.
    #[cfg(feature = "mesh")]
    Subagent(&'a SubagentSession),
}

impl StackRole<'_> {
    /// Whether sessions with this role may load modules from the local store.
    ///
    /// Remote-node guest subagents are confined to read-only built-in tools only.
    pub(super) const fn allow_store_modules(self) -> bool {
        match self {
            Self::Main(..) => true,
            #[cfg(feature = "mesh")]
            Self::Subagent(session) => !session.is_guest,
        }
    }

    /// Role determining whether workspace context discovery runs and whether user skills/rules
    /// may be exposed (`R13`).
    #[cfg(feature = "context-discovery")]
    pub(super) const fn prompt_role(self) -> crate::context_discovery::PromptRole {
        match self {
            Self::Main(..) => crate::context_discovery::PromptRole::Main,
            #[cfg(feature = "mesh")]
            Self::Subagent(session) if session.is_guest => {
                crate::context_discovery::PromptRole::Guest
            }
            #[cfg(feature = "mesh")]
            Self::Subagent(_) => crate::context_discovery::PromptRole::Subagent,
        }
    }
}

#[cfg(feature = "tool-board")]
impl StackRole<'_> {
    /// Who the agent is on the board, if its pack has one. It cannot choose that, so it has one
    /// vote on each post.
    pub(super) fn board_identity(
        self,
        data_dir: &Path,
        workspace: &Path,
        session_id: SessionId,
        preset: &ToolPackPreset,
    ) -> OmsResult<Option<BoardIdentity>> {
        match self {
            Self::Main(..) if has_tool_pack(preset, "board") => BoardIdentity::derive(
                data_dir,
                "main",
                &[
                    "oms-next main agent",
                    &workspace.to_string_lossy(),
                    &session_id.as_u64().to_string(),
                ],
            )
            .map(Some)
            .map_err(|error| format!("the agent has no name on the board: {error}")),
            Self::Main(..) => Ok(None),
            #[cfg(feature = "mesh")]
            Self::Subagent(session) => Ok(session.board_identity.clone()),
        }
    }
}
