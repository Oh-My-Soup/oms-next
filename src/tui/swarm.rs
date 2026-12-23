//! The swarm in the terminal UI: what the user does as its member `operator`, and what they see.
//!
//! Everything that others wrote is cleaned before it is shown. It only ever becomes a notice in the
//! transcript, so no text of an agent can look like a question for permission or answer one.

mod chat;
mod commands;
mod news;
#[cfg(test)]
#[cfg(all(
    feature = "provider-ollama",
    feature = "tool-board",
    feature = "tool-files"
))]
mod tests;

use std::{
    future::{Future, ready},
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use oms_admin::terminal_text::clean_terminal_text;
use oms_frontend_tui::NoticeLevel;
use oms_mesh::{
    address::{MemberAddress, MemberId},
    channels::{BusMessage, ChannelBus},
    error::{ErrorCode, MeshError},
};
use oms_security_runtime::StreamingLiteralRedactor;
use tokio::task::JoinSet;

pub(super) use self::news::SwarmNews;
use super::ui::{Ui, counted, excerpt};
use crate::{mesh_host::Swarm, mesh_options::MeshReach, runtime_stack::scrub_with_redactor};

/// The code of the notices, whichever name of the command was used.
const CODE: &str = "SWARM";
/// Longest quote of a message on one line, in characters.
const QUOTE_CHARS: usize = 160;
/// Most commands that wait for other nodes at the same time.
const MAX_ERRANDS: usize = 8;

/// What a command does.
type Work = Pin<Box<dyn Future<Output = ()> + Send>>;

/// The place from which the user takes part in the swarm.
#[derive(Clone)]
pub(super) struct SwarmDesk {
    swarm: Arc<Swarm>,
    ui: Ui,
    redactor: StreamingLiteralRedactor,
    /// The commands that wait for other nodes.
    errands: Arc<Mutex<JoinSet<()>>>,
}

impl SwarmDesk {
    pub(super) fn new(swarm: &Arc<Swarm>, ui: Ui, redactor: StreamingLiteralRedactor) -> Self {
        Self {
            swarm: Arc::clone(swarm),
            ui,
            redactor,
            errands: Arc::default(),
        }
    }

    fn errands(&self) -> MutexGuard<'_, JoinSet<()>> {
        self.errands.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Do the work of a command. If it can wait for another node, that happens in a task of its
    /// own, so that neither the user nor the end of the program waits for that node too.
    async fn run(&self, waits_for_others: bool, mut work: Work) {
        if !waits_for_others || *self.swarm.reach() == MeshReach::Process {
            return work.await;
        }
        let is_full = {
            let mut errands = self.errands();
            while errands.try_join_next().is_some() {}
            errands.len() >= MAX_ERRANDS
        };
        if is_full {
            let text = format!(
                "This was not done, because {} still wait for other nodes. Try it again later.",
                counted(MAX_ERRANDS as u64, "command")
            );
            return self.say(NoticeLevel::Warning, &text).await;
        }
        // The first step comes at once, so that commands take effect in the order of the user.
        let is_done = tokio::select! {
            biased;
            () = &mut work => true,
            () = ready(()) => false,
        };
        if !is_done {
            self.errands().spawn(work);
        }
    }

    /// End the commands that still wait for other nodes. They would keep the swarm open.
    async fn end_errands(&self) {
        let mut errands = std::mem::take(&mut *self.errands());
        while errands.try_join_next().is_some() {}
        let unfinished = errands.len();
        errands.shutdown().await;
        if unfinished > 0 {
            let text = format!(
                "The runtime has ended before {} got an answer from another node. `/swarm status` shows what has become of it.",
                counted(unfinished as u64, "command")
            );
            self.say(NoticeLevel::Warning, &text).await;
        }
    }

    fn bus(&self) -> &ChannelBus {
        self.swarm.bus()
    }

    /// Members of other nodes can start only a limited number of turns here in a while, unless
    /// somebody is here who sees it.
    pub(super) fn user_is_here(&self) {
        self.bus().operator_active();
    }

    fn operator(&self) -> MemberAddress {
        self.bus().address(&MemberId::operator())
    }

    /// A text that others can have written, without secrets and control characters.
    fn clean(&self, text: &str) -> String {
        clean_terminal_text(&scrub_with_redactor(&self.redactor, text))
    }

    async fn say(&self, level: NoticeLevel, text: &str) {
        self.ui.notice(level, CODE, self.clean(text)).await;
    }

    async fn report(&self, error: &MeshError) {
        let level = if error.code() == ErrorCode::Internal {
            NoticeLevel::Error
        } else {
            NoticeLevel::Warning
        };
        self.say(level, &sentence(&error.to_string())).await;
    }

    fn name_of(&self, member: &MemberAddress) -> String {
        name_of(self.bus(), member)
    }

    /// `Scout: the start of the message`, on one line.
    fn quote(&self, message: &BusMessage) -> String {
        format!(
            "{}: {}",
            self.name_of(&message.from),
            excerpt(message.body.as_str(), QUOTE_CHARS)
        )
    }
}

/// The name of a member as the user sees it. `you` is the user, so nobody else is shown like that.
fn name_of(bus: &ChannelBus, member: &MemberAddress) -> String {
    let name = bus.display(member);
    if name.eq_ignore_ascii_case("you") {
        format!("agent `{name}`")
    } else {
        name
    }
}

/// The text of an error as a sentence.
fn sentence(error: &str) -> String {
    let mut chars = error.chars();
    match chars.next() {
        Some(first) => format!("{}{}.", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}
