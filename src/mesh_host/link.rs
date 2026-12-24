//! What connects the session of one agent to the swarm: a tool of its own, and its mail behind the
//! output of every other tool.

use std::sync::{Arc, Weak};

use oms_mesh::address::MemberId;
use oms_sdk::{Middleware, Tool};
use oms_security_runtime::StreamingLiteralRedactor;

use super::{
    briefing::mail_rules,
    code_filter::CodeFilter,
    inbox::{Inbox, WithMail},
    swarm::Swarm,
    tool::SwarmTool,
};
use crate::config::OmsResult;

/// The connection of the session of one member.
pub(crate) struct SwarmLink {
    swarm: Weak<Swarm>,
    inbox: Arc<Inbox>,
    member: MemberId,
    /// What the agent has to know about messages that arrive after it has ended its turn.
    after_turn: &'static str,
    /// Whether the calls of the agent run without anybody seeing them.
    approves_unseen: bool,
}

impl SwarmLink {
    pub(super) fn new(
        swarm: &Arc<Swarm>,
        inbox: &Arc<Inbox>,
        member: &MemberId,
        after_turn: &'static str,
        approves_unseen: bool,
    ) -> Self {
        Self {
            swarm: Arc::downgrade(swarm),
            inbox: Arc::clone(inbox),
            member: member.clone(),
            after_turn,
            approves_unseen,
        }
    }

    pub(crate) fn of_main_agent(
        swarm: &Arc<Swarm>,
        after_turn: &'static str,
        approves_unseen: bool,
    ) -> Self {
        let (inbox, main) = (swarm.inbox(), MemberId::main());
        Self::new(swarm, inbox, &main, after_turn, approves_unseen)
    }

    /// The part of the system instructions that says how the agent knows messages of others.
    pub(crate) fn mail_rules(&self) -> String {
        mail_rules(&self.inbox.code())
    }

    /// `tool`, which then also brings along what others write to the agent while it works.
    pub(crate) fn with_mail(&self, tool: Arc<dyn Tool>) -> Arc<dyn Tool> {
        Arc::new(WithMail::new(tool, Arc::clone(&self.inbox)))
    }

    /// Takes the code of the messages out of every call before it is approved, also for the tools
    /// of store modules.
    pub(crate) fn code_filter(&self) -> Arc<dyn Middleware> {
        Arc::new(CodeFilter::new(Arc::clone(&self.inbox)))
    }

    /// The tool `swarm`, also under its name `mesh`.
    pub(crate) fn tools(&self) -> [Arc<dyn Tool>; 2] {
        SwarmTool::under_both_names(
            &self.swarm,
            &self.inbox,
            &self.member,
            self.after_turn,
            self.approves_unseen,
        )
        .map(|tool| Arc::new(tool) as Arc<dyn Tool>)
    }

    /// Keep the invitation to the mesh out of what the session stores and shows.
    pub(crate) fn protect_secrets(&self, redactor: &StreamingLiteralRedactor) -> OmsResult<()> {
        match self.swarm.upgrade() {
            Some(swarm) => swarm.protect_secrets(redactor),
            None => Ok(()),
        }
    }
}
