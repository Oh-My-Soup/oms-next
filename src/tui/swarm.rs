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

use std::sync::Arc;

use oms_admin::terminal_text::clean_terminal_text;
use oms_frontend_tui::NoticeLevel;
use oms_mesh::{
    address::{MemberAddress, MemberId},
    channels::{BusMessage, ChannelBus},
    error::{ErrorCode, MeshError},
};
use oms_security_runtime::StreamingLiteralRedactor;

pub(super) use self::news::SwarmNews;
use super::ui::{Ui, excerpt};
use crate::{mesh_host::Swarm, runtime_stack::scrub_with_redactor};

/// The code of the notices, whichever name of the command was used.
const CODE: &str = "SWARM";
/// Longest quote of a message on one line, in characters.
const QUOTE_CHARS: usize = 160;

/// The place from which the user takes part in the swarm.
#[derive(Clone)]
pub(super) struct SwarmDesk {
    swarm: Arc<Swarm>,
    ui: Ui,
    redactor: StreamingLiteralRedactor,
}

impl SwarmDesk {
    pub(super) fn new(swarm: &Arc<Swarm>, ui: Ui, redactor: StreamingLiteralRedactor) -> Self {
        Self {
            swarm: Arc::clone(swarm),
            ui,
            redactor,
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

    /// Show a text that others can have written. It gets neither secrets nor control characters.
    async fn say(&self, level: NoticeLevel, text: &str) {
        let text = clean_terminal_text(&scrub_with_redactor(&self.redactor, text));
        self.ui.notice(level, CODE, text).await;
    }

    async fn report(&self, error: &MeshError) {
        let level = if error.code() == ErrorCode::Internal {
            NoticeLevel::Error
        } else {
            NoticeLevel::Warning
        };
        self.say(level, &sentence(&error.to_string())).await;
    }

    /// `Scout: the start of the message`, on one line.
    fn quote(&self, message: &BusMessage) -> String {
        format!(
            "{}: {}",
            self.bus().display(&message.from),
            excerpt(message.body.as_str(), QUOTE_CHARS)
        )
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
