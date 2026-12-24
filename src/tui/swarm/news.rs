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
    channels::{
        BusEvent, BusMessage, ChannelBus, Destination, MAILBOX_CAPACITY, Mention, MessageId,
    },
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

use super::{CODE, QUOTE_CHARS, SwarmDesk, name_of, sentence};
use crate::tui::ui::{counted, excerpt};

/// Most lines in a minute about what members do and write to each other. Results of the subagents
/// on this node do not count.
const LINES_PER_MINUTE: u64 = 60;
/// Most messages to the user in a minute.
const LETTERS_PER_MINUTE: u64 = 20;
/// Most problems in a minute. Other nodes can cause some of them.
const PROBLEMS_PER_MINUTE: u64 = 20;
const MINUTE: Duration = Duration::from_secs(60);
/// Longest part of a message to the user that is shown at once, in characters.
const LETTER_CHARS: usize = 1000;
/// With so many messages in it, the mailbox of the user is emptied. A full one takes no more.
const MAX_UNREAD: usize = MAILBOX_CAPACITY / 2;
/// Most messages of this node whose answers are recognized.
const MAX_QUESTIONS: usize = 1024;
/// In front of every line of a text behind the first one, so that it does not look like a line of
/// the program. The interface repeats the mark if it has to break such a line.
const NEXT_LINE: &str = "\n│ ";
/// How the automatic answer of a turn begins that has failed.
const FAILURE: &str = "[the turn failed: ";
/// Longest wait for the last lines.
const END_LIMIT: Duration = Duration::from_secs(2);

/// The task that shows what happens.
pub(in crate::tui) struct SwarmNews {
    desk: SwarmDesk,
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl SwarmNews {
    pub(in crate::tui) fn start(desk: SwarmDesk) -> Self {
        let events = desk.bus().subscribe();
        let problems = desk.swarm.problems();
        let (stop, stopped) = oneshot::channel();
        Self {
            desk: desk.clone(),
            stop,
            task: tokio::spawn(show_news(desk, events, problems, stopped)),
        }
    }

    /// Show what has happened until now, and end. Commands that still wait for other nodes end too.
    pub(in crate::tui) async fn end(self) {
        self.desk.end_errands().await;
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
    let mut pace = Pace::new(Instant::now());
    loop {
        if let Some(left_out) = pace.renew(Instant::now()) {
            desk.say(NoticeLevel::Info, &left_out).await;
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
                    Some(Line::problem(format!(
                        "{} of the swarm are missing here. `/swarm status` shows who is there.",
                        counted(count, "event")
                    )))
                }
                Err(RecvError::Closed) => break,
            },
            Ok(problem) = problems.recv() => Some(Line::problem(sentence(&problem))),
            () = sleep_until(pace.end), if pace.has_left_out() => None,
            _ = &mut stopped => break,
        };
        if let Some(line) = line.filter(|line| pace.admits(line.kind)) {
            desk.show(&line).await;
        }
        desk.limit_unread();
    }
    if let Some(left_out) = pace.left_out() {
        desk.say(NoticeLevel::Info, &left_out).await;
    }
}

impl SwarmDesk {
    async fn show(&self, line: &Line) {
        // Control characters are gone by now, so none of them can take the marks away.
        let mut text = self.clean(&line.text).replace('\n', NEXT_LINE);
        if line.is_cut {
            text.push_str("\n`/swarm read` shows all of it.");
        }
        self.ui.notice(line.level, CODE, text).await;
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

/// What a line is about. Each kind has a limit of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// What a subagent on this node has done for a member of this node. There is no limit for it.
    Result,
    /// What members do and write to each other, and everything of this sort from other nodes.
    News,
    /// A message to the user.
    Letter,
    Problem,
}

/// The lines of one kind in the present minute.
struct Count {
    limit: u64,
    shown: u64,
    left_out: u64,
}

impl Count {
    const fn up_to(limit: u64) -> Self {
        Self {
            limit,
            shown: 0,
            left_out: 0,
        }
    }

    fn admits(&mut self) -> bool {
        let is_admitted = self.shown < self.limit;
        let count = if is_admitted {
            &mut self.shown
        } else {
            &mut self.left_out
        };
        *count = count.saturating_add(1);
        is_admitted
    }
}

/// Keeps agents that talk a lot from filling the transcript.
struct Pace {
    /// When the count starts again.
    end: Instant,
    news: Count,
    letters: Count,
    problems: Count,
}

impl Pace {
    fn new(now: Instant) -> Self {
        Self {
            end: now + MINUTE,
            news: Count::up_to(LINES_PER_MINUTE),
            letters: Count::up_to(LETTERS_PER_MINUTE),
            problems: Count::up_to(PROBLEMS_PER_MINUTE),
        }
    }

    /// Start to count again if the time is over. Returns what was left out until then, if anything.
    fn renew(&mut self, now: Instant) -> Option<String> {
        if now < self.end {
            return None;
        }
        std::mem::replace(self, Self::new(now)).left_out()
    }

    fn admits(&mut self, kind: Kind) -> bool {
        match kind {
            Kind::Result => true,
            Kind::News => self.news.admits(),
            Kind::Letter => self.letters.admits(),
            Kind::Problem => self.problems.admits(),
        }
    }

    fn has_left_out(&self) -> bool {
        [&self.news, &self.letters, &self.problems]
            .iter()
            .any(|count| count.left_out > 0)
    }

    /// How many lines were left out, and where the user finds them.
    fn left_out(&self) -> Option<String> {
        const LETTERS_HINT: &str = " `/swarm read` shows the latest ones.";
        const NEWS_HINT: &str = " `/irc` shows the channels.";
        let hints = [
            (&self.letters, "more message", "to you", LETTERS_HINT),
            (&self.news, "more line", "of the swarm", NEWS_HINT),
            (&self.problems, "more problem", "of the swarm", ""),
        ];
        let lines: Vec<_> = hints
            .iter()
            .filter(|(count, ..)| count.left_out > 0)
            .map(|(count, noun, about, hint)| {
                format!(
                    "{} {about} are not shown, because there were so many.{hint}",
                    counted(count.left_out, noun)
                )
            })
            .collect();
        (!lines.is_empty()).then(|| lines.join("\n"))
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Line {
    level: NoticeLevel,
    kind: Kind,
    text: String,
    /// The text goes on.
    is_cut: bool,
}

impl Line {
    const fn new(level: NoticeLevel, kind: Kind, text: String) -> Self {
        Self {
            level,
            kind,
            text,
            is_cut: false,
        }
    }

    const fn news(text: String) -> Self {
        Self::new(NoticeLevel::Info, Kind::News, text)
    }

    const fn problem(text: String) -> Self {
        Self::new(NoticeLevel::Warning, Kind::Problem, text)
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
    /// Where members of this node have written the latest messages. The first one is the oldest.
    questions: BTreeMap<MessageId, Destination>,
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
            questions: BTreeMap::new(),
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
            BusEvent::Notice(text) => Some(Line::problem(sentence(text))),
        }
    }

    /// Whether a message answers one that a member of this node has written.
    fn answers_us(&self, message: &BusMessage) -> bool {
        let question = message.reply_to.and_then(|id| self.questions.get(&id));
        question.is_some_and(|asked| match asked {
            Destination::Member(member) => *member == message.from,
            Destination::Channel(_) => *asked == message.to,
        })
    }

    /// Whether a message goes to a member of this node, and to nobody else in particular. An
    /// automatic answer in a channel names whoever has asked.
    fn is_for_here(&self, message: &BusMessage) -> bool {
        let recipient = match (&message.to, &message.mentions[..]) {
            (Destination::Member(member), _)
            | (Destination::Channel(_), [Mention::Member(member)]) => member,
            (Destination::Channel(_), _) => return false,
        };
        recipient.node == self.bus.node()
    }

    fn message(
        &mut self,
        message: &BusMessage,
        is_hidden: impl Fn(&ChannelName) -> bool,
    ) -> Option<Line> {
        let is_from_here = message.from.node == self.bus.node();
        if is_from_here {
            self.questions.insert(message.id, message.to.clone());
            if self.questions.len() > MAX_QUESTIONS {
                self.questions.pop_first();
            }
        }
        let own = |member: MemberId| self.bus.address(&member);
        let (main, operator) = (own(MemberId::main()), own(MemberId::operator()));
        // The user has written it themselves, or sees the call of the tool.
        if message.from == main || message.from == operator {
            return None;
        }
        let name = name_of(&self.bus, &message.from);
        let text = message.body.as_str();
        // Another node can say this about any message.
        let is_answer = message.flags.wake_relay
            && (is_from_here
                || self.subagents.contains_key(&message.from)
                || self.answers_us(message));
        let failure = text.strip_prefix(FAILURE).filter(|_| is_answer);
        let subagent = self.subagents.get_mut(&message.from);
        // Somebody has ended it, which is shown already.
        if failure.is_some() && subagent.is_none() && is_from_here {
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
            Destination::Member(to) => (format!("{name} → {}", name_of(&self.bus, to)), false),
        };
        // Another node can ask a subagent here under many names, and each one gets an answer.
        let kind = if is_answer && is_from_here && self.is_for_here(message) {
            Kind::Result
        } else if is_for_user {
            Kind::Letter
        } else {
            Kind::News
        };
        if let Some(reason) = failure {
            let reason = excerpt(reason.trim_end_matches(']'), LETTER_CHARS);
            let text = format!("{place} has failed:\n{reason}");
            return Some(Line::new(NoticeLevel::Warning, kind, text));
        }
        // A long text begins on a line of its own, so that all of it has the mark.
        let (gap, (text, is_cut)) = if is_for_user {
            ("\n", start_of_letter(text))
        } else {
            (" ", (excerpt(text, QUOTE_CHARS), false))
        };
        let line = if is_answer {
            let text = format!("{place} has finished:{gap}{text}");
            Line::new(NoticeLevel::Success, kind, text)
        } else {
            Line::new(NoticeLevel::Info, kind, format!("{place}:{gap}{text}"))
        };
        Some(Line { is_cut, ..line })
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
        Some(Line::news(format!("The node {name} is connected.")))
    }

    fn member(&mut self, record: &MemberRecord) -> Option<Line> {
        if !self.is_subagent(record) {
            return None;
        }
        let address = record.address();
        let name = name_of(&self.bus, &address);
        if record.state.has_ended() {
            self.subagents.remove(&address)?;
            return Some(Line::news(if record.state == MemberState::Killed {
                format!("{name} was ended.")
            } else {
                format!("{name} has stopped.")
            }));
        }
        let has_turn = has_turn(record.state);
        let Some(subagent) = self.subagents.get_mut(&address) else {
            self.learn(record);
            return Some(Line::news(self.start_of(record, &name)));
        };
        let has_finished = subagent.has_turn && !has_turn && !subagent.has_answered;
        if has_turn && !subagent.has_turn {
            subagent.has_answered = false;
        }
        subagent.has_turn = has_turn;
        let kind = if address.node == self.bus.node() {
            Kind::Result
        } else {
            Kind::News
        };
        let text = format!("{name} has finished its turn.");
        has_finished.then(|| Line::new(NoticeLevel::Success, kind, text))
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
                name_of(&self.bus, starter)
            ),
            Some(starter) if !is_main_or_user(&starter.member) => {
                format!("{} has started {name}{role}.", name_of(&self.bus, starter))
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
        Some(Line::news(format!(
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
        Some(Line::news(format!(
            "{} has opened {}{topic}",
            name_of(&self.bus, creator),
            channel.name
        )))
    }
}

const fn has_turn(state: MemberState) -> bool {
    matches!(state, MemberState::Working | MemberState::Waiting)
}

/// A message to the user with its lines, but not longer than a screen. Also returns whether there is
/// more of it.
fn start_of_letter(text: &str) -> (String, bool) {
    let start: String = text.chars().take(LETTER_CHARS).collect();
    if start.len() == text.len() {
        (start, false)
    } else {
        (format!("{}…", start.trim_end()), true)
    }
}

#[cfg(test)]
mod tests {
    use oms_mesh::{
        channels::{MemberSpec, OutgoingMessage},
        identity::MeshIdentity,
        one::{MeshOne, MeshOneConfig},
        protocol::MessageFlags,
    };

    use super::*;

    #[test]
    fn many_lines_are_counted_but_no_result_and_no_letter_is_lost_behind_them() {
        let start = Instant::now();
        let mut pace = Pace::new(start);
        for _ in 0..LINES_PER_MINUTE {
            assert!(pace.admits(Kind::News));
        }
        for _ in 0..3 {
            assert!(!pace.admits(Kind::News));
            assert!(pace.admits(Kind::Result));
            assert!(pace.admits(Kind::Letter));
            assert!(pace.admits(Kind::Problem));
        }
        for _ in 3..LETTERS_PER_MINUTE {
            assert!(pace.admits(Kind::Letter));
        }
        assert!(!pace.admits(Kind::Letter));
        assert_eq!(pace.renew(start), None);

        let left_out = pace.renew(start + MINUTE).unwrap();
        let hints: Vec<_> = left_out.lines().collect();
        assert_eq!(hints.len(), 2, "{left_out}");
        assert!(hints[0].starts_with("1 more message to you"), "{left_out}");
        assert!(hints[0].contains("`/swarm read`"), "{left_out}");
        assert!(hints[1].starts_with("3 more lines"), "{left_out}");
        assert!(pace.admits(Kind::News));
        assert!(!pace.has_left_out());
    }

    /// A message with the flag of an automatic answer, which another node can set on anything.
    fn claimed_answer(
        from: &MemberAddress,
        to: Destination,
        number: usize,
        reply_to: Option<MessageId>,
    ) -> BusEvent {
        BusEvent::Message(std::sync::Arc::new(BusMessage {
            id: format!("0123456789ab-1-{number}").parse().unwrap(),
            from: from.clone(),
            to,
            body: "done".parse().unwrap(),
            reply_to,
            flags: MessageFlags {
                wake_relay: true,
                ..MessageFlags::default()
            },
            mentions: Vec::new(),
            sent_at_ms: 0,
            channel_seq: None,
        }))
    }

    #[tokio::test]
    async fn another_node_cannot_get_around_the_limit_with_answers_to_nobody() {
        let mesh = MeshOne::start(MeshOneConfig::in_memory()).await.unwrap();
        let bus = mesh.bus();
        let mut reporter = Reporter::new(bus.clone());
        let start = Instant::now();
        let mut pace = Pace::new(start);
        let elsewhere = MeshIdentity::from_secret_bytes(&[7; 32]).node_id();
        let peer = MemberAddress::new(elsewhere, "main".parse().unwrap());
        let to_main = Destination::Channel(ChannelName::main());

        let mut shown = 0;
        for number in 0..100 {
            let event = claimed_answer(&peer, to_main.clone(), number, None);
            let line = reporter.line(&event, |_| false).unwrap();
            assert!(!line.text.contains("has finished"), "{line:?}");
            shown += u64::from(pace.admits(line.kind));
        }
        assert_eq!(shown, LINES_PER_MINUTE);
        let left_out = pace.renew(start + MINUTE).unwrap();
        assert!(left_out.starts_with("40 more lines"), "{left_out}");

        // A real answer is one to a message that somebody here has sent to this member.
        let question = "ba9876543210-1-1".parse().unwrap();
        let to_operator = Destination::Member(bus.address(&MemberId::operator()));
        let other = MemberAddress::new(elsewhere, "Other".parse().unwrap());
        reporter
            .questions
            .insert(question, Destination::Member(peer.clone()));
        for (from, is_answer) in [(&peer, true), (&other, false)] {
            let event = claimed_answer(from, to_operator.clone(), 200, Some(question));
            let line = reporter.line(&event, |_| false).unwrap();
            assert_eq!(line.text.contains("has finished"), is_answer, "{line:?}");
            assert_eq!(line.kind, Kind::Letter, "it counts all the same");
        }
    }

    #[tokio::test]
    async fn answers_of_a_subagent_to_another_node_count() {
        let mesh = MeshOne::start(MeshOneConfig::in_memory()).await.unwrap();
        let bus = mesh.bus();
        let mut reporter = Reporter::new(bus.clone());
        let elsewhere = MeshIdentity::from_secret_bytes(&[7; 32]).node_id();
        let scout = bus.address(&"Scout".parse().unwrap());
        let here = bus.address(&MemberId::main());
        let there = MemberAddress::new(elsewhere, "main".parse().unwrap());
        for (asker, kind) in [(here, Kind::Result), (there, Kind::News)] {
            let direct = claimed_answer(&scout, Destination::Member(asker.clone()), 1, None);
            let to_main = Destination::Channel(ChannelName::main());
            let mut in_channel = claimed_answer(&scout, to_main, 2, None);
            if let BusEvent::Message(message) = &mut in_channel {
                std::sync::Arc::make_mut(message)
                    .mentions
                    .push(Mention::Member(asker));
            }
            for event in [direct, in_channel] {
                let line = reporter.line(&event, |_| false).unwrap();
                assert!(line.text.contains("has finished"), "{line:?}");
                assert_eq!(line.kind, kind, "{line:?}");
            }
        }
    }

    #[tokio::test]
    async fn only_what_the_user_does_not_know_and_wants_to_see_is_news() {
        let mesh = MeshOne::start(MeshOneConfig::in_memory()).await.unwrap();
        let bus = mesh.bus();
        let worker = |name: &str| MemberSpec::worker(name.parse().unwrap(), "".parse().unwrap());
        let _members = [
            MemberSpec::main(),
            MemberSpec::operator(),
            worker("Scout"),
            worker("You"),
        ]
        .map(|member| bus.register(member).unwrap());
        let mut reporter = Reporter::new(bus.clone());
        let mut events = bus.subscribe();
        let (news, letter) = (Kind::News, Kind::Letter);
        for (from, to, is_hidden, line) in [
            ("main", "#main", false, None),
            ("operator", "#main", false, None),
            ("Scout", "#main", false, Some((news, "#main Scout: hello"))),
            ("Scout", "#main", true, None),
            (
                "Scout",
                "operator",
                true,
                Some((letter, "Scout → you:\nhello")),
            ),
            ("Scout", "main", true, Some((news, "Scout → main: hello"))),
            // Only the user is `you`.
            (
                "You",
                "#main",
                false,
                Some((news, "#main agent `You`: hello")),
            ),
            (
                "Scout",
                "You",
                true,
                Some((news, "Scout → agent `You`: hello")),
            ),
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
            let expected =
                line.map(|(kind, text)| Line::new(NoticeLevel::Info, kind, text.to_owned()));
            assert_eq!(shown, expected, "{from} to {to}");
        }
    }
}
