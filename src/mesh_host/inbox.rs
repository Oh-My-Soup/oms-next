//! Messages of the swarm on their way into the context of an agent.
//!
//! Nobody interrupts an agent that works. What others write to it waits, and reaches the model at
//! its next step: behind the output of a tool or behind the prompt of a turn.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use async_trait::async_trait;
use oms_contracts::{
    CapabilitySpec, ConflictFootprint, ContentBlock, ToolDescriptor, ToolInvocation, ToolOutput,
};
use oms_mesh::{
    address::MemberId,
    channels::{ChannelBus, MemberEvent, SteerNote, Unread},
    command::message_text,
};
use oms_sdk::{SdkError, Tool, ToolExecutionContext};
use serde_json::Value;

/// Longest text of messages that one step brings along.
const MAX_BATCH_BYTES: usize = 64 * 1024;
/// Longest text that waits here. What comes after it is counted as missing.
const MAX_WAITING_BYTES: usize = 4 * 1024 * 1024;

/// Some messages as text, oldest first.
#[derive(Debug, Default)]
pub(super) struct Batch {
    texts: Vec<String>,
    /// Messages behind these that nobody will see.
    missed: u64,
}

impl Batch {
    pub(super) fn is_empty(&self) -> bool {
        self.texts.is_empty() && self.missed == 0
    }

    /// The text for the model. It says that these are not the words of the user.
    pub(super) fn text(&self) -> String {
        let mut parts = vec!["Messages from the swarm:".to_owned()];
        parts.extend(self.texts.iter().cloned());
        if self.missed > 0 {
            parts.push(format!(
                "({} more messages are missing here, because too many were waiting. You can still read those of a channel.)",
                self.missed
            ));
        }
        parts.join("\n\n")
    }
}

#[derive(Debug, Default)]
struct Waiting {
    texts: VecDeque<String>,
    bytes: usize,
    missed: u64,
}

impl Waiting {
    fn push(&mut self, text: String) {
        self.push_at(text, false);
    }

    fn push_front(&mut self, text: String) {
        self.push_at(text, true);
    }

    fn push_at(&mut self, text: String, front: bool) {
        let text = shortened(text, MAX_BATCH_BYTES);
        let bytes = self.bytes.saturating_add(text.len());
        if bytes > MAX_WAITING_BYTES {
            self.missed = self.missed.saturating_add(1);
            return;
        }
        self.bytes = bytes;
        if front {
            self.texts.push_front(text);
        } else {
            self.texts.push_back(text);
        }
    }
}

/// What an agent has not read yet.
#[derive(Debug)]
pub(super) struct Inbox {
    bus: ChannelBus,
    member: MemberId,
    waiting: Mutex<Waiting>,
}

impl Inbox {
    pub(super) fn new(bus: ChannelBus, member: MemberId) -> Self {
        Self {
            bus,
            member,
            waiting: Mutex::default(),
        }
    }

    fn waiting(&self) -> MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keep what an event brings. An instruction is read before everything else.
    pub(super) fn take_in(&self, event: MemberEvent) {
        match event {
            MemberEvent::Wake(turn) => self.add(Unread {
                messages: turn.messages,
                missed: turn.missed,
            }),
            MemberEvent::Steer(SteerNote { from, note }) => {
                let text = shortened(
                    format!(
                        "Instruction from {}, which comes before everything else that you are doing:\n{}",
                        self.bus.display(&from),
                        indented(note.as_str())
                    ),
                    MAX_BATCH_BYTES,
                );
                self.waiting().push_front(text);
            }
        }
    }

    fn add(&self, Unread { messages, missed }: Unread) {
        let texts: Vec<_> = messages
            .iter()
            .map(|message| message_text(&self.bus, message))
            .collect();
        let mut waiting = self.waiting();
        waiting.missed = waiting.missed.saturating_add(missed);
        for text in texts {
            waiting.push(text);
        }
    }

    /// Keep something that the agent should know although nobody wrote it to them.
    #[cfg(any(feature = "frontend-tui", feature = "tool-board"))]
    pub(super) fn note(&self, text: String) {
        self.waiting().push(text);
    }

    /// Take everything out of the mailbox, for example before the member leaves for a while.
    pub(super) fn collect(&self) {
        // Without a member of this name there is no mailbox.
        if let Ok(unread) = self.bus.take_unread(&self.member) {
            self.add(unread);
        }
    }

    /// The next messages for the model.
    pub(super) fn next_batch(&self) -> Batch {
        self.collect();
        let mut waiting = self.waiting();
        let mut batch = Batch::default();
        let mut bytes: usize = 0;
        while let Some(text) = waiting
            .texts
            .pop_front_if(|text| bytes == 0 || bytes.saturating_add(text.len()) <= MAX_BATCH_BYTES)
        {
            bytes = bytes.saturating_add(text.len());
            batch.texts.push(text);
        }
        waiting.bytes = waiting.bytes.saturating_sub(bytes);
        if waiting.texts.is_empty() {
            batch.missed = std::mem::take(&mut waiting.missed);
        }
        batch
    }

    /// Whether messages wait here that are no longer in the mailbox.
    pub(super) fn has_waiting(&self) -> bool {
        let waiting = self.waiting();
        !waiting.texts.is_empty() || waiting.missed > 0
    }

    /// Keep a batch that did not reach the model.
    pub(super) fn put_back(&self, batch: Batch) {
        let mut waiting = self.waiting();
        waiting.missed = waiting.missed.saturating_add(batch.missed);
        for text in batch.texts.into_iter().rev() {
            waiting.bytes = waiting.bytes.saturating_add(text.len());
            waiting.texts.push_front(text);
        }
    }

    /// Forget everything, because another session begins.
    pub(super) fn clear(&self) {
        *self.waiting() = Waiting::default();
    }
}

/// `text` with every line moved to the right, so that no line of it looks like a line of ours.
fn indented(text: &str) -> String {
    let lines: Vec<_> = text.lines().map(|line| format!("    {line}")).collect();
    lines.join("\n")
}

/// The start of a text that is longer than `max_bytes`, with a note that it is not all.
pub(super) fn shortened(mut text: String, max_bytes: usize) -> String {
    const NOTE: &str = "\n[shortened]";
    if text.len() > max_bytes {
        text.truncate(text.floor_char_boundary(max_bytes.saturating_sub(NOTE.len())));
        text.push_str(NOTE);
    }
    text
}

/// A tool that also brings along what others have written to its agent in the meantime.
pub(super) struct WithMail {
    tool: Arc<dyn Tool>,
    inbox: Arc<Inbox>,
}

impl WithMail {
    pub(super) fn new(tool: Arc<dyn Tool>, inbox: Arc<Inbox>) -> Self {
        Self { tool, inbox }
    }
}

#[async_trait]
impl Tool for WithMail {
    fn descriptor(&self) -> ToolDescriptor {
        self.tool.descriptor()
    }

    fn invocation_capabilities(&self, arguments: &Value) -> Result<Vec<CapabilitySpec>, SdkError> {
        self.tool.invocation_capabilities(arguments)
    }

    fn invocation_footprint(&self, arguments: &Value) -> Option<ConflictFootprint> {
        self.tool.invocation_footprint(arguments)
    }

    async fn execute(
        &self,
        invocation: ToolInvocation,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, SdkError> {
        let cancel = ctx.cancel.clone();
        let mut output = self.tool.execute(invocation, ctx).await?;
        // The model does not read the output of a call that was cancelled.
        if !cancel.is_cancelled() {
            let mail = self.inbox.next_batch();
            if !mail.is_empty() {
                output
                    .content_blocks
                    .push(ContentBlock::Text { text: mail.text() });
            }
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority_messages_cannot_grow_the_waiting_queue_past_its_limit() {
        let mut waiting = Waiting::default();
        let message = "x".repeat(MAX_BATCH_BYTES);
        for _ in 0..(MAX_WAITING_BYTES / MAX_BATCH_BYTES + 10) {
            waiting.push_front(message.clone());
        }
        assert!(waiting.bytes <= MAX_WAITING_BYTES);
        assert!(waiting.missed > 0);
    }
}
