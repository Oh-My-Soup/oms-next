//! The swarm of a session: the agent that the user talks to, its subagents, and with a mesh also
//! members on other machines.
//!
//! `oms-mesh` carries the messages, knows who is there and decides who may do what. This module
//! runs the members of this process: every subagent has a session of its own in the same database,
//! and every agent has a tool for the swarm and gets what others write to it.
//!
//! # Security Invariants
//! - `#![forbid(unsafe_code)]`
//! - A subagent never has more rights than the agent that started it, see [`authority`]. One that
//!   somebody on another node started only reads the workspace.
//! - It asks at the same trusted place as the main agent, with its name in front, see
//!   [`approvals`].
//! - The number of subagents, how many of them stand below each other, and the text that waits for
//!   an agent are limited.
//! - Messages of others stand behind a random code of the session, so nothing that an agent reads
//!   can pass for one, see [`inbox`]. The code is never part of what a tool or another member gets.
//! - Turns that local subagents start for each other are limited, see [`relayed_turns`].
//! - An invitation to a mesh comes from the environment. No session, notice or file gets it.

#![forbid(unsafe_code)]

mod agent;
mod approvals;
mod authority;
mod briefing;
mod host;
mod inbox;
mod link;
mod main_member;
mod network;
mod relayed_turns;
#[cfg(feature = "tool-board")]
mod shared_memory;
#[cfg(feature = "tool-board")]
mod signed_board;
mod subagent;
mod swarm;
mod tool;
mod turn;

#[cfg(feature = "frontend-tui")]
pub(crate) use self::host::MAX_SUBAGENTS;
#[cfg(feature = "tool-board")]
pub(crate) use self::signed_board::sign_board;
pub(crate) use self::{
    agent::Agent,
    authority::may_delegate,
    link::SwarmLink,
    main_member::MainMember,
    swarm::{MeshKeeper, Swarm},
};
