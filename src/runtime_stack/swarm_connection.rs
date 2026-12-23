//! Connects the session of an agent to its swarm.

use std::{path::Path, sync::Arc};

use oms_contracts::SessionId;
use oms_kernel::AuthorityLayers;
use oms_sdk::Tool;
use oms_security_runtime::StreamingLiteralRedactor;

use super::role::{Client, StackRole};
use crate::{
    config::{OmsResult, ToolPackPreset},
    mesh_host::{Agent, MainMember, Swarm, SwarmLink, may_delegate},
    mesh_options::MeshSettings,
    tools::has_tool_pack,
};
#[cfg(feature = "tool-board")]
use crate::{mesh_host::sign_board, tools::BoardIdentity};

/// Most requests to the model in one turn of a subagent. Nobody is there to tell it to go on.
const SUBAGENT_TURN_STEPS: usize = 64;

/// What is different in the session of a subagent.
pub(crate) struct SubagentSession {
    pub(crate) authority: AuthorityLayers,
    /// Goes behind the other system instructions.
    pub(crate) instructions: String,
    pub(crate) link: SwarmLink,
    /// Who it is on the board, if it has one.
    #[cfg(feature = "tool-board")]
    pub(crate) board_identity: Option<BoardIdentity>,
}

/// The place of a session in its swarm.
pub(super) enum Connection<'a> {
    /// It has no swarm.
    None,
    Main {
        swarm: Arc<Swarm>,
        link: SwarmLink,
        /// Whether the user takes part with commands.
        has_operator: bool,
    },
    Subagent(&'a SubagentSession),
}

impl Client {
    /// Whether the user can start subagents too. Elsewhere only the tool of the main agent uses the
    /// swarm.
    const fn has_commands(self) -> bool {
        match self {
            #[cfg(feature = "frontend-tui")]
            Self::TerminalUi => true,
            Self::SingleTurn => false,
            #[cfg(feature = "frontend-acp")]
            Self::Ide => false,
        }
    }

    /// What the main agent has to know about messages that arrive after it has ended its turn.
    const fn after_turn(self) -> &'static str {
        match self {
            #[cfg(feature = "frontend-tui")]
            Self::TerminalUi => {
                "You can end your turn while subagents work: their results start your next one."
            }
            Self::SingleTurn => {
                "All subagents end with your turn, so `wait` for their results before you answer."
            }
            #[cfg(feature = "frontend-acp")]
            Self::Ide => {
                "When you end your turn, you see results only with the next prompt of the user, so `wait` for those that your answer needs."
            }
        }
    }

    fn needs_swarm(self, preset: &ToolPackPreset) -> bool {
        self.has_commands() || has_tool_pack(preset, "mesh")
    }
}

impl<'a> StackRole<'a> {
    /// The rights of the session. Without a swarm they would be `own`.
    pub(super) fn authority(
        self,
        mut own: AuthorityLayers,
        preset: &ToolPackPreset,
    ) -> AuthorityLayers {
        match self {
            Self::Main(_, client) => {
                if client.needs_swarm(preset) {
                    may_delegate(&mut own);
                }
                own
            }
            Self::Subagent(session) => session.authority,
        }
    }

    /// Who the agent is on the board, if its pack has one. It cannot choose that, so it has one
    /// vote on each post.
    #[cfg(feature = "tool-board")]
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
            Self::Subagent(session) => Ok(session.board_identity.clone()),
        }
    }

    /// Find or start the swarm of the session. `approves_unseen` says that nobody is asked before
    /// a call runs. `notices` gets what the user should know.
    pub(super) async fn connect(
        self,
        session_id: SessionId,
        settings: MeshSettings,
        data_dir: &Path,
        preset: &ToolPackPreset,
        approves_unseen: bool,
        notices: &mut Vec<String>,
    ) -> Connection<'a> {
        let (keeper, client) = match self {
            Self::Main(keeper, client) => (keeper, client),
            Self::Subagent(session) => return Connection::Subagent(session),
        };
        if !client.needs_swarm(preset) {
            return Connection::None;
        }
        let swarm = keeper
            .swarm_for(session_id, settings, data_dir, notices)
            .await;
        match swarm {
            Some(swarm) => Connection::Main {
                link: SwarmLink::of_main_agent(&swarm, client.after_turn(), approves_unseen),
                swarm,
                has_operator: client.has_commands(),
            },
            None => Connection::None,
        }
    }
}

impl Connection<'_> {
    const fn link(&self) -> Option<&SwarmLink> {
        match self {
            Self::None => None,
            Self::Main { link, .. } => Some(link),
            Self::Subagent(session) => Some(&session.link),
        }
    }

    /// The system instructions of the session. Without a swarm they would be `own`.
    pub(super) fn instructions(&self, own: String) -> String {
        match self {
            Self::None => own,
            Self::Main { link, .. } => format!("{own}\n\n{}", link.mail_rules()),
            Self::Subagent(session) => format!("{own}\n\n{}", session.instructions),
        }
    }

    /// Keep the invitation to the mesh out of what the session stores and shows.
    pub(super) fn protect_secrets(&self, redactor: &StreamingLiteralRedactor) -> OmsResult<()> {
        self.link()
            .map_or(Ok(()), |link| link.protect_secrets(redactor))
    }

    /// `tool` as this agent has it: it brings along what others write to the agent, and the board
    /// knows the agent by its `identity`.
    pub(super) fn adapt(
        &self,
        tool: Arc<dyn Tool>,
        #[cfg(feature = "tool-board")] identity: Option<&BoardIdentity>,
    ) -> Arc<dyn Tool> {
        #[cfg(feature = "tool-board")]
        let tool = match identity {
            Some(identity) => sign_board(tool, identity),
            None => tool,
        };
        match self.link() {
            Some(link) => link.with_mail(tool),
            None => tool,
        }
    }

    /// The tools of the pack `mesh`.
    pub(super) fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.link().map_or_default(|link| link.tools().into())
    }

    pub(super) const fn max_turn_steps(&self) -> Option<usize> {
        match self {
            Self::None | Self::Main { .. } => None,
            Self::Subagent(_) => Some(SUBAGENT_TURN_STEPS),
        }
    }

    /// Let the main agent take its place in the swarm, now that its session has started.
    pub(super) fn join(
        self,
        agent: impl FnOnce() -> Agent,
        notices: &mut Vec<String>,
    ) -> Option<MainMember> {
        let Self::Main {
            swarm,
            has_operator,
            ..
        } = self
        else {
            return None;
        };
        MainMember::join(swarm, agent(), has_operator)
            .inspect_err(|problem| {
                notices.push(format!("The agent cannot start subagents: {problem}."));
            })
            .ok()
    }
}
