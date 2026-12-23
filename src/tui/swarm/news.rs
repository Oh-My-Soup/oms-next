//! What happens in the swarm, as short lines in the transcript.
//!
//! A task of its own shows them, so neither a turn nor a question for permission waits for it.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use oms_frontend_tui::NoticeLevel;
use oms_mesh::{
    address::{ChannelName, MemberAddress, MemberId},
    channels::{BusEvent, BusMessage, ChannelBus, Destination, MAILBOX_CAPACITY},
    command::message_text,
    identity::NodeId,
    roster::{ChannelRecord, MemberRecord, MemberState},
};
use tokio::{
    sync::{
        broadcast::{self, error::RecvError},
        oneshot,
    },
    task::JoinHandle,
    time::{Instant, sleep_until, timeout},
};

use super::{QUOTE_CHARS, SwarmDesk, sentence};
use crate::tui::ui::{counted, excerpt};

/// Most lines in a minute. Results and problems do not count.
const LINES_PER_MINUTE: u64 = 60;
const MINUTE: Duration = Duration::from_secs(60);
/// Longest part of a message to the user that is shown at once, in characters.
const LETTER_CHARS: usize = 1000;
/// With so many messages in it, the mailbox of the user is emptied. A full one takes no more.
const MAX_UNREAD: usize = MAILBOX_CAPACITY / 2;
/// How the automatic answer of a turn begins that has failed.
const FAILURE: &str = "[the turn failed: ";
/// Longest wait for the last lines.
const END_LIMIT: Duration = Duration::from_secs(2);

/// The task that shows what happens.
pub(in crate::tui) struct SwarmNews {
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl SwarmNews {
    pub(in crate::tui) fn start(desk: SwarmDesk) -> Self {
        let events = desk.bus().subscribe();
        let problems = desk.swarm.problems();
        let (stop, stopped) = oneshot::channel();
        Self {
            stop,
            task: tokio::spawn(show_news(desk, events, problems, stopped)),
        }
    }

    /// Show what has happened until now, and end.
    pub(in crate::tui) async fn end(self) {
        // The task has ended already if it was aborted.
        self.stop.send(()).ok();
        let abort = self.task.abort_handle();
        if timeout(END_LIMIT, self.task).await.is_err() {
            abort.abort();
        }
    }
}

async fn show_news(
    desk: SwarmDesk,
    mut events: broadcast::Receiver<BusEvent>,
    mut problems: broadcast::Receiver<String>,
    mut stopped: oneshot::Receiver<()>,
) {
    let mut reporter = Reporter::new(desk.bus().clone());
    let mut pace = Pace::new();
    loop {
        if let Some(left_out) = pace.renew() {
            desk.say_left_out(left_out).await;
        }
        let line = tokio::select! {
            biased;
            event = events.recv() => match event {
                Ok(event) => {
                    desk.copy_to_main(&event);
                    reporter.line(&event, |channel| desk.swarm.is_hidden(channel))
                }
                Err(RecvError::Lagged(count)) => {
                    reporter = Reporter::new(desk.bus().clone());
                    Some(Line::warning(format!(
                        "{} of the swarm are missing here. `/swarm status` shows who is there.",
                        counted(count, "event")
                    )))
                }
                Err(RecvError::Closed) => break,
            },
            Ok(problem) = problems.recv() => Some(Line::warning(sentence(&problem))),
            () = sleep_until(pace.end), if pace.left_out > 0 => None,
            _ = &mut stopped => break,
        };
        if let Some(line) = line.filter(|line| pace.admits(line.level)) {
            desk.say(line.level, &line.text).await;
        }
        desk.limit_unread();
    }
    if pace.left_out > 0 {
        desk.say_left_out(pace.left_out).await;
    }
}

impl SwarmDesk {
    async fn say_left_out(&self, count: u64) {
        let text = format!(
            "{} of the swarm are not shown, because there were so many. `/irc` shows the channels.",
            counted(count, "more line")
        );
        self.say(NoticeLevel::Info, &text).await;
    }

    /// The user expects that the main agent knows what stands in the transcript, so it also gets
    /// what the user and other members write to each other.
    fn copy_to_main(&self, event: &BusEvent) {
        let BusEvent::Message(message) = event else {
            return;
        };
        let Destination::Member(to) = &message.to else {
            return;
        };
        let bus = self.bus();
        let (main, operator) = (bus.address(&MemberId::main()), self.operator());
        let is_of_user = message.from == operator || *to == operator;
        if is_of_user && message.from != main && *to != main {
            self.swarm.tell_main(format!(
                "Not to you, but you should know it. {} wrote to {}:\n{}",
                bus.display(&message.from),
                bus.display(to),
                message_text(bus, message)
            ));
        }
    }

    fn limit_unread(&self) {
        let operator = MemberId::operator();
        if self.bus().unread_count(&operator) >= MAX_UNREAD {
            // Without this member there is nothing to empty.
            self.bus().take_unread(&operator).ok();
        }
    }
}

/// Keeps agents that talk a lot from filling the transcript.
struct Pace {
    /// When the count starts again.
    end: Instant,
    shown: u64,
    left_out: u64,
}

impl Pace {
    fn new() -> Self {
        Self {
            end: Instant::now() + MINUTE,
            shown: 0,
            left_out: 0,
        }
    }

    /// Start to count again if the time is over. Returns how many lines were left out, if any.
    fn renew(&mut self) -> Option<u64> {
        if Instant::now() < self.end {
            return None;
        }
        let left_out = std::mem::replace(self, Self::new()).left_out;
        (left_out > 0).then_some(left_out)
    }

    fn admits(&mut self, level: NoticeLevel) -> bool {
        if level != NoticeLevel::Info {
            return true;
        }
        let is_admitted = self.shown < LINES_PER_MINUTE;
        let count = if is_admitted {
            &mut self.shown
        } else {
            &mut self.left_out
        };
        *count = count.saturating_add(1);
        is_admitted
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Line {
    level: NoticeLevel,
    text: String,
}

impl Line {
    const fn info(text: String) -> Self {
        Self {
            level: NoticeLevel::Info,
            text,
        }
    }

    const fn success(text: String) -> Self {
        Self {
            level: NoticeLevel::Success,
            text,
        }
    }

    const fn warning(text: String) -> Self {
        Self {
            level: NoticeLevel::Warning,
            text,
        }
    }
}

/// A subagent that runs.
struct Subagent {
    has_turn: bool,
    /// The output of its turn has gone back to whoever asked.
    has_answered: bool,
}

/// Finds out what the user does not know yet.
struct Reporter {
    bus: ChannelBus,
    /// The subagents on this node, and those that this node has started elsewhere.
    subagents: BTreeMap<MemberAddress, Subagent>,
    nodes: BTreeMap<NodeId, String>,
    channels: BTreeSet<ChannelName>,
}

impl Reporter {
    /// Everybody who is there already is no news.
    fn new(bus: ChannelBus) -> Self {
        let mut reporter = Self {
            nodes: bus
                .nodes()
                .into_iter()
                .map(|(node, name, _)| (node, name.to_string()))
                .collect(),
            channels: bus
                .channels()
                .into_iter()
                .map(|channel| channel.name)
                .collect(),
            subagents: BTreeMap::new(),
            bus,
        };
        for record in reporter.bus.members() {
            reporter.learn(&record);
        }
        reporter
    }

    fn is_subagent(&self, record: &MemberRecord) -> bool {
        let own = self.bus.node();
        record
            .spawned_by
            .as_ref()
            .is_some_and(|starter| record.node_id == own || starter.node == own)
    }

    fn learn(&mut self, record: &MemberRecord) {
        if self.is_subagent(record) && !record.state.has_ended() {
            let subagent = Subagent {
                has_turn: has_turn(record.state),
                has_answered: false,
            };
            self.subagents.insert(record.address(), subagent);
        }
    }

    fn line(&mut self, event: &BusEvent, is_hidden: impl Fn(&ChannelName) -> bool) -> Option<Line> {
        match event {
            BusEvent::Message(message) => self.message(message, is_hidden),
            BusEvent::Member(record) => self
                .new_node(record.node_id)
                .or_else(|| self.member(record)),
            BusEvent::MemberGone(address) => self.gone(address),
            BusEvent::Channel(channel) => self.channel(channel),
            BusEvent::ChannelGone(_) => None,
            BusEvent::Notice(text) => Some(Line::warning(sentence(text))),
        }
    }

    fn message(
        &mut self,
        message: &BusMessage,
        is_hidden: impl Fn(&ChannelName) -> bool,
    ) -> Option<Line> {
        let own = |member: MemberId| self.bus.address(&member);
        let (main, operator) = (own(MemberId::main()), own(MemberId::operator()));
        // The user has written it themselves, or sees the call of the tool.
        if message.from == main || message.from == operator {
            return None;
        }
        let name = self.bus.display(&message.from);
        let text = message.body.as_str();
        let is_answer = message.flags.wake_relay;
        let failure = text.strip_prefix(FAILURE).filter(|_| is_answer);
        let subagent = self.subagents.get_mut(&message.from);
        // Somebody has ended it, which is shown already.
        if failure.is_some() && subagent.is_none() && message.from.node == self.bus.node() {
            return None;
        }
        if let Some(subagent) = subagent.filter(|_| is_answer) {
            subagent.has_answered = true;
        }

        let (place, is_for_user) = match &message.to {
            Destination::Channel(channel) if is_hidden(channel) => return None,
            Destination::Channel(channel) => (format!("{channel} {name}"), false),
            Destination::Member(to) if is_answer && (*to == main || *to == operator) => {
                (name, *to == operator)
            }
            Destination::Member(to) if *to == operator => (format!("{name} → you"), true),
            Destination::Member(to) => (format!("{name} → {}", self.bus.display(to)), false),
        };
        if let Some(reason) = failure {
            let reason = excerpt(reason.trim_end_matches(']'), LETTER_CHARS);
            return Some(Line::warning(format!("{place} has failed: {reason}")));
        }
        let text = if is_for_user {
            letter(text)
        } else {
            excerpt(text, QUOTE_CHARS)
        };
        Some(if is_answer {
            Line::success(format!("{place} has finished: {text}"))
        } else {
            Line::info(format!("{place}: {text}"))
        })
    }

    fn new_node(&mut self, node: NodeId) -> Option<Line> {
        if node == self.bus.node() || self.nodes.contains_key(&node) {
            return None;
        }
        let nodes = self.bus.nodes();
        let (_, name, _) = nodes.iter().find(|(id, ..)| *id == node)?;
        self.nodes.insert(node, name.to_string());
        for record in self.bus.members() {
            if record.node_id == node {
                self.learn(&record);
            }
        }
        Some(Line::info(format!("The node {name} is connected.")))
    }

    fn member(&mut self, record: &MemberRecord) -> Option<Line> {
        if !self.is_subagent(record) {
            return None;
        }
        let address = record.address();
        let name = self.bus.display(&address);
        if record.state.has_ended() {
            self.subagents.remove(&address)?;
            return Some(Line::info(if record.state == MemberState::Killed {
                format!("{name} was ended.")
            } else {
                format!("{name} has stopped.")
            }));
        }
        let has_turn = has_turn(record.state);
        let Some(subagent) = self.subagents.get_mut(&address) else {
            self.learn(record);
            return Some(Line::info(self.start_of(record, &name)));
        };
        let has_finished = subagent.has_turn && !has_turn && !subagent.has_answered;
        if has_turn && !subagent.has_turn {
            subagent.has_answered = false;
        }
        subagent.has_turn = has_turn;
        has_finished.then(|| Line::success(format!("{name} has finished its turn.")))
    }

    fn start_of(&self, record: &MemberRecord, name: &str) -> String {
        let role = if record.role.is_empty() {
            String::new()
        } else {
            format!(" ({})", record.role)
        };
        let is_main_or_user =
            |member: &MemberId| [MemberId::main(), MemberId::operator()].contains(member);
        match &record.spawned_by {
            Some(starter) if starter.node != self.bus.node() => format!(
                "{} has started {name}{role} on this node, where it can only read.",
                self.bus.display(starter)
            ),
            Some(starter) if !is_main_or_user(&starter.member) => {
                format!("{} has started {name}{role}.", self.bus.display(starter))
            }
            _ => format!("{name}{role} has started."),
        }
    }

    fn gone(&mut self, address: &MemberAddress) -> Option<Line> {
        self.subagents.remove(address);
        let is_gone = self.bus.nodes().iter().all(|(id, ..)| *id != address.node);
        if !is_gone {
            return None;
        }
        let name = self.nodes.remove(&address.node)?;
        Some(Line::info(format!(
            "The node {name} is not connected any more."
        )))
    }

    fn channel(&mut self, channel: &ChannelRecord) -> Option<Line> {
        let is_new = self.channels.insert(channel.name.clone());
        let creator = &channel.created_by;
        let is_known = [MemberId::main(), MemberId::operator()]
            .iter()
            .any(|member| self.bus.address(member) == *creator);
        if !is_new || is_known || channel.archived {
            return None;
        }
        let topic = if channel.topic.is_empty() {
            String::new()
        } else {
            format!(": {}", channel.topic)
        };
        Some(Line::info(format!(
            "{} has opened {}{topic}",
            self.bus.display(creator),
            channel.name
        )))
    }
}

const fn has_turn(state: MemberState) -> bool {
    matches!(state, MemberState::Working | MemberState::Waiting)
}

/// A message to the user with its lines, but not longer than a screen.
fn letter(text: &str) -> String {
    let start: String = text.chars().take(LETTER_CHARS).collect();
    if start.len() == text.len() {
        start
    } else {
        format!("{}…\n`/swarm read` shows all of it.", start.trim_end())
    }
}

#[cfg(test)]
mod tests {
    use oms_mesh::{
        channels::{MemberSpec, OutgoingMessage},
        one::{MeshOne, MeshOneConfig},
    };

    use super::*;

    #[test]
    fn many_lines_are_counted_but_no_result_is_left_out() {
        let mut pace = Pace::new();
        for _ in 0..LINES_PER_MINUTE {
            assert!(pace.admits(NoticeLevel::Info));
        }
        for _ in 0..3 {
            assert!(!pace.admits(NoticeLevel::Info));
            assert!(pace.admits(NoticeLevel::Success));
            assert!(pace.admits(NoticeLevel::Warning));
        }
        assert_eq!(pace.renew(), None);
        pace.end = Instant::now();
        assert_eq!(pace.renew(), Some(3));
        assert!(pace.admits(NoticeLevel::Info));
    }

    #[tokio::test]
    async fn only_what_the_user_does_not_know_and_wants_to_see_is_news() {
        let mesh = MeshOne::start(MeshOneConfig::in_memory()).await.unwrap();
        let bus = mesh.bus();
        let scout = MemberSpec::worker("Scout".parse().unwrap(), "".parse().unwrap());
        let _members = [MemberSpec::main(), MemberSpec::operator(), scout]
            .map(|member| bus.register(member).unwrap());
        let mut reporter = Reporter::new(bus.clone());
        let mut events = bus.subscribe();
        for (from, to, is_hidden, line) in [
            ("main", "#main", false, None),
            ("operator", "#main", false, None),
            ("Scout", "#main", false, Some("#main Scout: hello")),
            ("Scout", "#main", true, None),
            ("Scout", "operator", true, Some("Scout → you: hello")),
            ("Scout", "main", true, Some("Scout → main: hello")),
        ] {
            let message = OutgoingMessage::new(to.parse().unwrap(), "hello".parse().unwrap());
            bus.send(&from.parse().unwrap(), message).await.unwrap();
            let event = loop {
                let event = events.recv().await.unwrap();
                if matches!(event, BusEvent::Message(_)) {
                    break event;
                }
            };
            let shown = reporter.line(&event, |_| is_hidden);
            let expected = line.map(|line| Line::info(line.to_owned()));
            assert_eq!(shown, expected, "{from} to {to}");
        }
    }
}
