//! Prints a turn of `oms-next run` while it happens: the answer to stdout, and everything else to
//! stderr.

use std::io::{self, Write};

use oms_admin::terminal_text::{TerminalTextFilter, clean_terminal_text};
use oms_contracts::EngineEvent;

use crate::config::OmsResult;

/// Most characters of the reasoning that are shown after the answer.
const REASONING_PREVIEW_CHARS: usize = 400;

/// Shows the events of one turn as text, or only collects the reasoning if `shows_text` is off.
///
/// A reader can close stdout at any time, as `head` does. The turn still runs to its end, and
/// [`Self::finish`] returns the error.
pub(super) struct TurnPrinter<O, E> {
    stdout: O,
    stderr: E,
    shows_text: bool,
    filter: TerminalTextFilter,
    /// The answer as it came, also the part that could not be written.
    streamed_text: String,
    reasoning_text: String,
    dropped_events: u64,
    is_mid_line: bool,
    write_error: Option<io::Error>,
}

impl<O: Write, E: Write> TurnPrinter<O, E> {
    pub(super) fn new(stdout: O, stderr: E, shows_text: bool) -> Self {
        Self {
            stdout,
            stderr,
            shows_text,
            filter: TerminalTextFilter::default(),
            streamed_text: String::new(),
            reasoning_text: String::new(),
            dropped_events: 0,
            is_mid_line: false,
            write_error: None,
        }
    }

    pub(super) fn reasoning_text(&self) -> &str {
        &self.reasoning_text
    }

    pub(super) fn show(&mut self, event: EngineEvent) {
        if let EngineEvent::AssistantReasoningDelta { delta, .. } = &event {
            self.reasoning_text.push_str(delta);
        }
        if !self.shows_text {
            return;
        }
        match event {
            EngineEvent::AssistantTextDelta { delta, .. } => {
                let clean = self.filter.push(&delta);
                self.write(&clean);
                self.streamed_text.push_str(&delta);
            }
            EngineEvent::ToolCallStatus {
                logical_call_id,
                tool_name,
                state,
                ..
            } => {
                // The message before a tool call is complete.
                self.end_message();
                self.note(&format!(
                    "[tool #{}: {} -> {state:?}]",
                    logical_call_id.as_u64(),
                    clean_terminal_text(&tool_name),
                ));
            }
            EngineEvent::ToolProgress(update) => self.note(&format!(
                "[tool #{} progress] {}",
                update.logical_call_id.as_u64(),
                clean_terminal_text(&update.message)
            )),
            EngineEvent::ToolCallFinished { result, .. } => self.note(&format!(
                "[tool #{} ({}) finished]",
                result.logical_call_id.as_u64(),
                clean_terminal_text(&result.tool_name)
            )),
            EngineEvent::TurnFailed { code, message, .. } => {
                self.end_line();
                self.note_coded("turn_failed", &code, &message);
            }
            EngineEvent::Warning { code, message } => self.note_coded("warning", &code, &message),
            EngineEvent::Error { code, message } => self.note_coded("error", &code, &message),
            _ => {}
        }
    }

    /// Tell the user that `skipped` events were lost, because the output was too slow.
    pub(super) fn show_lag(&mut self, skipped: u64) {
        self.dropped_events = self.dropped_events.saturating_add(skipped);
        if self.shows_text {
            self.note(&format!(
                "[warning:event_stream_lagged] dropped {skipped} event(s); final output will be reconciled"
            ));
        }
    }

    /// End the message, and the line that it leaves open.
    pub(super) fn end_line(&mut self) {
        self.end_message();
        if self.is_mid_line {
            self.write("\n");
        }
    }

    /// Print what is missing of the answer `final_text`, and the beginning of the reasoning.
    ///
    /// Fails if a part of the answer could not be written.
    pub(super) fn finish(mut self, final_text: &str, reasoning: Option<&str>) -> OmsResult<()> {
        let is_missing = self.streamed_text.is_empty();
        let is_incomplete = self.dropped_events > 0 && final_text != self.streamed_text;
        if !final_text.is_empty() && (is_missing || is_incomplete) {
            if !is_missing {
                self.note(&format!(
                    "[warning:stream_reconciled] event stream lagged ({} dropped; streamed {} of {} bytes); emitting reconciled final output:",
                    self.dropped_events,
                    self.streamed_text.len(),
                    final_text.len()
                ));
            }
            self.write(&clean_terminal_text(final_text));
            self.write("\n");
        }
        if let Some(thought) = reasoning.map(clean_terminal_text) {
            let preview: String = thought.chars().take(REASONING_PREVIEW_CHARS).collect();
            let suffix = if preview.len() < thought.len() {
                "…"
            } else {
                ""
            };
            self.note(&format!("[thinking] {preview}{suffix}"));
        }
        match self.write_error {
            Some(error) => Err(format!("failed to write the answer to stdout: {error}")),
            None => Ok(()),
        }
    }

    /// Print the text that the filter still holds at the end of a message.
    fn end_message(&mut self) {
        let rest = self.filter.finish();
        self.write(&rest);
    }

    fn write(&mut self, text: &str) {
        if text.is_empty() || self.write_error.is_some() {
            return;
        }
        let written = self
            .stdout
            .write_all(text.as_bytes())
            .and_then(|()| self.stdout.flush());
        match written {
            Ok(()) => self.is_mid_line = !text.ends_with('\n'),
            Err(error) => self.write_error = Some(error),
        }
    }

    #[expect(
        clippy::let_underscore_must_use,
        reason = "a closed stderr must not end the turn"
    )]
    fn note(&mut self, line: &str) {
        let _ = writeln!(self.stderr, "{line}");
    }

    fn note_coded(&mut self, kind: &str, code: &str, message: &str) {
        self.note(&format!(
            "[{kind}:{}] {}",
            clean_terminal_text(code),
            clean_terminal_text(message)
        ));
    }
}

#[cfg(test)]
mod tests {
    use oms_contracts::{SessionId, TurnId};

    use super::*;

    fn text(delta: &str) -> EngineEvent {
        EngineEvent::AssistantTextDelta {
            session_id: SessionId::initial(),
            turn_id: TurnId::initial(),
            delta: delta.to_owned(),
        }
    }

    fn output_of(events: &[&str], dropped: u64, final_text: &str) -> String {
        let mut stdout = Vec::new();
        let mut printer = TurnPrinter::new(&mut stdout, io::sink(), true);
        for delta in events {
            printer.show(text(delta));
        }
        if dropped > 0 {
            printer.show_lag(dropped);
        }
        printer.end_line();
        printer.finish(final_text, None).unwrap();
        String::from_utf8(stdout).unwrap()
    }

    #[test]
    fn the_answer_is_printed_once_and_completely() {
        assert_eq!(output_of(&["a", "b"], 0, "ab"), "ab\n");
        assert_eq!(output_of(&["ab\n"], 0, "ab\n"), "ab\n");
        assert_eq!(output_of(&[], 0, "ab"), "ab\n");
        assert_eq!(output_of(&["a"], 3, "ab"), "a\nab\n");
        assert_eq!(output_of(&["ab"], 3, "ab"), "ab\n");
        assert_eq!(output_of(&[], 0, ""), "");
    }

    #[test]
    fn a_closed_stdout_is_reported_at_the_end() {
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut printer = TurnPrinter::new(Closed, Closed, true);
        printer.show(text("a"));
        printer.end_line();
        let error = printer.finish("a", None).unwrap_err();
        assert!(error.contains("stdout"), "{error}");
    }
}
