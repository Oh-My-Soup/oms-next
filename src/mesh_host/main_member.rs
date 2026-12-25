//! The main agent as a member of the swarm, and beside it the user of the terminal UI.

use std::{future::ready, sync::Arc, time::Duration};

use oms_mesh::{
    address::MemberId,
    channels::{MemberEvent, MemberHandle, MemberSpec},
};
use oms_runtime::{RuntimeError, SessionCoordinator, TurnSummary};
use oms_sdk::CancelSignal;
use oms_security_runtime::StreamingLiteralRedactor;

use super::{
    agent::Agent,
    swarm::Swarm,
    turn::{TurnLimit, outcome, run_turn},
};
use crate::config::OmsResult;

/// The place of the main agent in the swarm. It ends together with the runtime of the session.
pub(crate) struct MainMember {
    swarm: Arc<Swarm>,
    member: MemberHandle,
    /// The user, if there are commands with which they can take part.
    _operator: Option<MemberHandle>,
}

impl MainMember {
    /// Take the place of the main agent. From now on it can start subagents, which get a part of
    /// what `agent` has.
    pub(crate) fn join(swarm: Arc<Swarm>, agent: Agent, has_operator: bool) -> OmsResult<Self> {
        let bus = swarm.bus();
        let register = |spec| bus.register(spec).map_err(|error| error.to_string());
        let member = register(MemberSpec::main())?;
        let operator = has_operator
            .then(|| register(MemberSpec::operator()))
            .transpose()?;
        swarm.host().open(agent);
        Ok(Self {
            swarm,
            member,
            _operator: operator,
        })
    }

    #[cfg(feature = "frontend-tui")]
    pub(crate) fn swarm(&self) -> &Arc<Swarm> {
        &self.swarm
    }

    /// Run a turn of the main agent with `prompt`, and with everything that others have written to
    /// it. Without a prompt, only the messages are there.
    pub(crate) async fn run_turn(
        &mut self,
        coordinator: &mut SessionCoordinator,
        redactor: &StreamingLiteralRedactor,
        prompt: &str,
        cancel: CancelSignal,
    ) -> Result<TurnSummary, RuntimeError> {
        self.stay();
        // The member was asked to start a turn, or the user asks now. In both cases this is it.
        self.member.begin_turn().ok();
        self.take_events().await;
        let inbox = self.swarm.inbox();
        let result = run_turn(
            &self.member,
            inbox,
            coordinator,
            prompt.to_owned(),
            cancel,
            TurnLimit::Unlimited,
        )
        .await;
        let outcome = outcome(&result, redactor, inbox);
        self.member.finish_turn(outcome).await;
        result
    }

    /// Somebody can have ended the member, but the main agent is still there.
    fn stay(&mut self) {
        let bus = self.swarm.bus();
        let has_ended = bus
            .member(&MemberId::main())
            .is_ok_and(|record| record.state.has_ended());
        if has_ended {
            if let Ok(member) = bus.register(MemberSpec::main()) {
                self.member = member;
            }
        }
    }

    /// Put everything that has already happened into the inbox.
    async fn take_events(&self) {
        while let Some(event) = self.event_so_far().await {
            self.swarm.inbox().take_in(event);
        }
    }

    async fn event_so_far(&self) -> Option<MemberEvent> {
        tokio::select! {
            biased;
            event = self.member.next_event() => event,
            () = ready(()) => None,
        }
    }

    /// Resolves when somebody asks the main agent something while it has nothing to do. The
    /// question then waits for [`Self::run_turn`] or [`Self::postpone`].
    #[cfg(feature = "frontend-tui")]
    pub(crate) async fn is_asked(&self) {
        match self.member.next_event().await {
            Some(event) => self.swarm.inbox().take_in(event),
            // Somebody has ended the member. It comes back with the next turn.
            None => std::future::pending().await,
        }
    }

    /// Keep what the main agent was asked for its next turn, which the user starts.
    #[cfg(feature = "frontend-tui")]
    pub(crate) async fn postpone(&self) {
        let nothing = oms_mesh::channels::TurnOutcome::Finished(String::new());
        self.member.finish_turn(nothing).await;
    }

    /// End all subagents and wait for them, at most for `limit`. What the main agent has not read
    /// yet stays for the next runtime of its session.
    pub(crate) async fn close(mut self, limit: Duration) {
        self.stay();
        self.swarm.host().close(self.swarm.bus(), limit).await;
        self.take_events().await;
        self.swarm.inbox().collect();
    }
}
