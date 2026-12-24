//! What the worker tells the interface.

use oms_frontend_tui::{InteractiveRuntimeUpdate, NoticeLevel};
use tokio::sync::mpsc;

/// The way to the interface. If the interface is gone, the program is ending, and nobody misses
/// what is sent.
#[derive(Debug, Clone)]
pub(super) struct Ui {
    updates: mpsc::Sender<InteractiveRuntimeUpdate>,
}

impl Ui {
    pub(super) fn new(updates: mpsc::Sender<InteractiveRuntimeUpdate>) -> Self {
        Self { updates }
    }

    pub(super) fn sender(&self) -> &mpsc::Sender<InteractiveRuntimeUpdate> {
        &self.updates
    }

    /// Send an update. Returns whether the interface still takes any.
    pub(super) async fn send(&self, update: InteractiveRuntimeUpdate) -> bool {
        self.updates.send(update).await.is_ok()
    }

    /// Send a measurement, which may get lost while the interface is busy.
    #[expect(
        clippy::let_underscore_must_use,
        reason = "the next measurement replaces one that got lost"
    )]
    pub(super) fn send_sample(&self, update: InteractiveRuntimeUpdate) {
        let _ = self.updates.try_send(update);
    }

    /// Answer a command.
    pub(super) async fn info(&self, code: &str, message: impl Into<String>) {
        self.notice(NoticeLevel::Info, code, message.into()).await;
    }

    /// Confirm that something was done.
    pub(super) async fn success(&self, code: &str, message: impl Into<String>) {
        self.notice(NoticeLevel::Success, code, message.into())
            .await;
    }

    /// Tell about something that needs attention.
    pub(super) async fn warning(&self, code: &str, message: impl Into<String>) {
        self.notice(NoticeLevel::Warning, code, message.into())
            .await;
    }

    /// Tell about a failure.
    pub(super) async fn error(&self, code: &str, message: impl Into<String>) {
        self.notice(NoticeLevel::Error, code, message.into()).await;
    }

    pub(super) async fn notice(&self, level: NoticeLevel, code: &str, message: String) {
        self.send(InteractiveRuntimeUpdate::Notice {
            level,
            code: code.to_owned(),
            message,
        })
        .await;
    }
}

/// Put a text of several lines, such as the error of a server, on one line.
pub(super) fn single_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" | ")
}

/// The start of a text for a list, on one line.
pub(super) fn excerpt(text: &str, max_chars: usize) -> String {
    let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if words.chars().count() <= max_chars {
        return words;
    }
    let start: String = words.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{}…", start.trim_end())
}

/// A number with its thousands apart, as in `12,345`.
pub(super) fn grouped(number: u64) -> String {
    let digits = number.to_string();
    let mut text = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

/// A count with its noun, as in `1 message` or `12 messages`.
pub(super) fn counted(number: u64, noun: &str) -> String {
    let plural = if number == 1 { "" } else { "s" };
    format!("{} {noun}{plural}", grouped(number))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_excerpts_are_easy_to_read() {
        for (number, text) in [
            (0, "0"),
            (999, "999"),
            (1_000, "1,000"),
            (1_234_567, "1,234,567"),
        ] {
            assert_eq!(grouped(number), text);
        }
        assert_eq!(counted(1, "turn"), "1 turn");
        assert_eq!(counted(1_200, "turn"), "1,200 turns");
        assert_eq!(excerpt("  one\n two  ", 7), "one two");
        assert_eq!(excerpt("one two three", 8), "one two…");
    }
}
