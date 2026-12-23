//! Whose session a runtime is for: the agent that the user talks to, or one of its subagents.

#[cfg(feature = "mesh")]
use super::swarm_connection::SubagentSession;
#[cfg(feature = "mesh")]
pub(crate) use crate::mesh_host::MeshKeeper;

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
    #[cfg(feature = "frontend-acp")]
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
