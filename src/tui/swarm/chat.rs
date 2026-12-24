//! `/irc`: the channels and members of the swarm as a chat.

use std::time::{SystemTime, UNIX_EPOCH};

use oms_frontend_tui::{NoticeLevel, format_age};
use oms_mesh::{
    address::{ChannelName, MemberId, Recipient},
    channels::{BusMessage, DeliveryOutcome, OutgoingMessage, PostReceipt, RemoteDelivery},
    error::MeshError,
    text::{Body, Label},
};

use super::SwarmDesk;
use crate::tui::ui::{counted, excerpt};

const USAGE: &str = "`/irc #channel <message>` writes to everybody in a channel, and `/irc @name <message>` to one member. More: `/irc read #channel`, `/irc who`, `/irc join`, `/irc part` and `/irc create #channel [topic]`.";

/// Messages of `#main` behind the list of channels.
const SHORT_PAGE: usize = 8;
/// Messages of a channel that the user reads.
const LONG_PAGE: usize = 30;
/// Longest part of a message that `/irc read` shows, in characters.
const READ_CHARS: usize = 600;

/// What the user wants from the chat.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Chat {
    Overview,
    Who,
    Read(ChannelName),
    Join(ChannelName),
    Part(ChannelName),
    Create { channel: ChannelName, topic: Label },
    Write { to: Recipient, text: Body },
}

impl Chat {
    fn parse(arg: &str) -> Result<Self, String> {
        let (word, rest) = split_word(arg);
        let explained = |error: MeshError| super::sentence(&error.to_string());
        let channel = |name: &str| match name {
            "" => Err(format!("Which channel? {USAGE}")),
            name => name.parse::<ChannelName>().map_err(explained),
        };
        match word.to_ascii_lowercase().as_str() {
            "" | "list" => Ok(Self::Overview),
            "who" | "names" => Ok(Self::Who),
            "read" if rest.is_empty() => Ok(Self::Read(ChannelName::main())),
            "read" => channel(rest).map(Self::Read),
            "join" => channel(rest).map(Self::Join),
            "part" | "leave" => channel(rest).map(Self::Part),
            "create" => {
                let (name, topic) = split_word(rest);
                Ok(Self::Create {
                    channel: channel(name)?,
                    topic: topic.parse().map_err(explained)?,
                })
            }
            _ if word.starts_with('#') && rest.is_empty() => channel(word).map(Self::Read),
            _ if word.starts_with(['#', '@']) => {
                // People write `@Scout: look at this`.
                let to: Recipient = word
                    .trim_end_matches([':', ','])
                    .parse()
                    .map_err(explained)?;
                if rest.is_empty() {
                    return Err(format!(
                        "What is the message? `/irc {word} <message>` sends it."
                    ));
                }
                let text = rest.parse().map_err(explained)?;
                Ok(Self::Write { to, text })
            }
            _ => Err(format!("There is no `/irc {word}`. {USAGE}")),
        }
    }
}

/// The first word of a text, and everything behind it.
fn split_word(text: &str) -> (&str, &str) {
    let text = text.trim();
    let (word, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    (word, rest.trim_start())
}

impl SwarmDesk {
    /// Run what stands behind `/irc`.
    pub(in crate::tui) async fn run_chat(&self, arg: &str) {
        let chat = match Chat::parse(arg) {
            Ok(chat) => chat,
            Err(problem) => return self.say(NoticeLevel::Warning, &problem).await,
        };
        let desk = self.clone();
        let waits_for_others = matches!(chat, Chat::Create { .. } | Chat::Write { .. });
        let work = Box::pin(async move { desk.do_chat(chat).await });
        self.run(waits_for_others, work).await;
    }

    async fn do_chat(&self, chat: Chat) {
        let done = match chat {
            Chat::Overview => self.overview().await,
            Chat::Who => Ok((NoticeLevel::Info, self.who())),
            Chat::Read(channel) => self.read(&channel).await,
            Chat::Join(channel) => self.join(&channel),
            Chat::Part(channel) => self.part(&channel),
            Chat::Create { channel, topic } => self.create(channel, topic).await,
            Chat::Write { to, text } => self.write(to, text).await,
        };
        match done {
            Ok((level, text)) => self.say(level, &text).await,
            Err(error) => self.report(&error).await,
        }
    }

    async fn overview(&self) -> Result<(NoticeLevel, String), MeshError> {
        let bus = self.bus();
        let members = bus.members();
        let mut lines = vec!["Channels".to_owned()];
        lines.extend(bus.channels().iter().map(|channel| {
            let count = members
                .iter()
                .filter(|member| {
                    !member.state.has_ended() && member.channels.contains(&channel.name)
                })
                .count();
            let mut parts = vec![format!(
                "  {}  {}",
                channel.name,
                counted(count as u64, "member")
            )];
            if channel.archived {
                parts.push("closed".to_owned());
            } else if self.swarm.is_hidden(&channel.name) {
                parts.push("you have left it".to_owned());
            }
            if !channel.topic.is_empty() {
                parts.push(channel.topic.to_string());
            }
            parts.join(" · ")
        }));
        let main = ChannelName::main();
        let page = bus.read(&main, None, SHORT_PAGE).await?;
        if page.messages.is_empty() {
            lines.push(format!("Nobody has written to {main} yet."));
        } else {
            lines.push(format!("Latest in {main}"));
            lines.extend(
                page.messages
                    .iter()
                    .map(|message| format!("  {} ({})", self.quote(message), age(message))),
            );
        }
        lines.push(USAGE.to_owned());
        Ok((NoticeLevel::Info, lines.join("\n")))
    }

    fn who(&self) -> String {
        let bus = self.bus();
        let mut lines = vec!["Who is there".to_owned()];
        lines.extend(
            bus.members()
                .iter()
                .filter(|member| !member.state.has_ended())
                .map(|member| {
                    let channels: Vec<_> =
                        member.channels.iter().map(ToString::to_string).collect();
                    let mut parts = vec![format!(
                        "  {}: {}",
                        self.name_of(&member.address()),
                        member.state
                    )];
                    if !member.role.is_empty() {
                        parts.push(member.role.to_string());
                    }
                    parts.push(channels.join(" "));
                    parts.join(" · ")
                }),
        );
        lines.push(
            "`main` is the agent that you talk to, and `operator` is you. `/swarm status` also shows who has ended."
                .to_owned(),
        );
        lines.join("\n")
    }

    async fn read(&self, channel: &ChannelName) -> Result<(NoticeLevel, String), MeshError> {
        let page = self.bus().read(channel, None, LONG_PAGE).await?;
        if page.messages.is_empty() {
            let text = format!("Nobody has written to {channel} yet.");
            return Ok((NoticeLevel::Info, text));
        }
        let mut lines = vec![match page.channel.topic.as_str() {
            "" => channel.to_string(),
            topic => format!("{channel} · {topic}"),
        }];
        lines.extend(page.messages.iter().map(|message| {
            format!(
                "  {} ({}): {}",
                self.name_of(&message.from),
                age(message),
                excerpt(message.body.as_str(), READ_CHARS)
            )
        }));
        Ok((NoticeLevel::Info, lines.join("\n")))
    }

    fn join(&self, channel: &ChannelName) -> Result<(NoticeLevel, String), MeshError> {
        let is_new = self.bus().join(&MemberId::operator(), channel)?;
        let was_hidden = self.swarm.is_hidden(channel);
        self.swarm.show(channel);
        Ok(if is_new || was_hidden {
            let text = format!("You are in {channel} now. Its messages appear here.");
            (NoticeLevel::Success, text)
        } else {
            (NoticeLevel::Info, format!("You are in {channel} already."))
        })
    }

    fn part(&self, channel: &ChannelName) -> Result<(NoticeLevel, String), MeshError> {
        // A channel that others have opened can be hidden too.
        if !self
            .bus()
            .channels()
            .iter()
            .any(|known| known.name == *channel)
        {
            return Err(MeshError::NotFound {
                what: "channel",
                name: channel.to_string(),
            });
        }
        self.bus().part(&MemberId::operator(), channel)?;
        self.swarm.hide(channel);
        let text = format!("You have left {channel}. Its messages do not appear here any more.");
        Ok((NoticeLevel::Success, text))
    }

    async fn create(
        &self,
        channel: ChannelName,
        topic: Label,
    ) -> Result<(NoticeLevel, String), MeshError> {
        let change = self
            .bus()
            .create_channel(&MemberId::operator(), channel, topic)
            .await?;
        let name = &change.channel.name;
        self.swarm.show(name);
        let elsewhere = match &change.remote {
            RemoteDelivery::Failed { reason } => {
                format!(" Other nodes do not know it yet: {reason}.")
            }
            RemoteDelivery::None | RemoteDelivery::Relayed => String::new(),
        };
        let text = format!("{name} is open, and you are in it.{elsewhere}");
        Ok((NoticeLevel::Success, text))
    }

    async fn write(&self, to: Recipient, text: Body) -> Result<(NoticeLevel, String), MeshError> {
        let place = match &to {
            Recipient::Channel(channel) => channel.to_string(),
            Recipient::Everyone => format!("{} @all", ChannelName::main()),
            Recipient::Member(member) => {
                format!("→ {}", self.name_of(&self.bus().resolve(member)?))
            }
        };
        let quote = excerpt(text.as_str(), READ_CHARS);
        let message = OutgoingMessage::new(to, text);
        let receipt = self.bus().send(&MemberId::operator(), message).await?;
        let level = if receipt.undelivered().is_some() {
            NoticeLevel::Warning
        } else {
            NoticeLevel::Success
        };
        let mut lines = vec![format!("{place} you: {quote}")];
        lines.extend(self.fate_of(&receipt));
        Ok((level, lines.join("\n")))
    }

    /// What became of a message, as far as the user has to know it.
    fn fate_of(&self, receipt: &PostReceipt) -> Vec<String> {
        let is_for_one = receipt.deliveries.len() == 1;
        let mut lines: Vec<_> = receipt
            .deliveries
            .iter()
            .filter_map(|delivery| {
                let name = self.name_of(&delivery.to);
                match &delivery.outcome {
                    DeliveryOutcome::Woken | DeliveryOutcome::Revived => {
                        Some(format!("{name} starts to work on it."))
                    }
                    DeliveryOutcome::Injected if is_for_one => {
                        Some(format!("{name} reads it at its next step."))
                    }
                    DeliveryOutcome::Queued if is_for_one => {
                        Some(format!("{name} reads it in its next turn."))
                    }
                    DeliveryOutcome::Injected | DeliveryOutcome::Queued => None,
                    DeliveryOutcome::Failed { reason } => {
                        Some(format!("{name} did not get it: {reason}."))
                    }
                }
            })
            .collect();
        if let RemoteDelivery::Failed { reason } = &receipt.remote {
            lines.push(format!("Other nodes did not get it: {reason}."));
        }
        if !receipt.unreached.is_empty() {
            let names: Vec<_> = receipt
                .unreached
                .iter()
                .map(|name| match name.strip_prefix("agent://") {
                    Some(name) => format!("@{name}"),
                    None => name.clone(),
                })
                .collect();
            lines.push(format!("Nobody here has the name {}.", names.join(", ")));
        }
        lines
    }
}

fn age(message: &BusMessage) -> String {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        });
    format_age(now_ms.saturating_sub(message.sent_at_ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_needs_a_place_and_a_text() {
        let channel = |name: &str| name.parse::<ChannelName>().unwrap();
        let write = |to: &str, text: &str| Chat::Write {
            to: to.parse().unwrap(),
            text: text.parse().unwrap(),
        };
        for (arg, chat) in [
            ("", Chat::Overview),
            ("who", Chat::Who),
            ("read", Chat::Read(channel("#main"))),
            ("read ops", Chat::Read(channel("#ops"))),
            ("#Ops", Chat::Read(channel("#ops"))),
            ("JOIN #ops", Chat::Join(channel("#ops"))),
            ("part #ops", Chat::Part(channel("#ops"))),
            (
                "create #ops  where the work goes",
                Chat::Create {
                    channel: channel("#ops"),
                    topic: "where the work goes".parse().unwrap(),
                },
            ),
            ("#ops hello  there", write("#ops", "hello  there")),
            ("@Scout: look\nat this", write("Scout", "look\nat this")),
            ("@all lunch?", write("all", "lunch?")),
            ("@laptop/Scout hi", write("laptop/Scout", "hi")),
        ] {
            assert_eq!(Chat::parse(arg), Ok(chat), "{arg:?}");
        }
        for (arg, problem) in [
            ("@Scout", "What is the message?"),
            ("join", "Which channel?"),
            ("hello everybody", "There is no `/irc hello`"),
            ("#a,b hello", "channel"),
        ] {
            let told = Chat::parse(arg).unwrap_err();
            assert!(told.contains(problem), "{arg:?}: {told}");
        }
    }
}
