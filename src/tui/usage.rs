//! What the open session has used: `/context` and `/usage`.

use std::time::Duration;

use oms_contracts::{CanonicalMessage, ContentBlock, MessageRole, TokenUsage};
use oms_runtime::TurnSummary;

use super::{
    TuiWorkerState,
    commands::NO_RUNTIME,
    model_commands::model_name,
    reports::observer_summary,
    ui::{counted, grouped},
};

/// Counts since the session was opened here.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct SessionUsage {
    turns: u64,
    failed_turns: u64,
    tool_calls: u64,
    tokens: TokenUsage,
    time: Duration,
    tokens_per_second: Option<f64>,
    context: ContextSize,
}

/// How many tokens the next request sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContextSize {
    /// Counted by the provider for the last request.
    Reported(u64),
    /// Only the conversation, without instructions and tools.
    Estimated(u64),
}

impl Default for ContextSize {
    fn default() -> Self {
        Self::Estimated(0)
    }
}

impl ContextSize {
    const fn tokens(self) -> u64 {
        match self {
            Self::Reported(tokens) | Self::Estimated(tokens) => tokens,
        }
    }
}

impl SessionUsage {
    pub(super) fn add_turn(
        &mut self,
        turn: &TurnSummary,
        time: Duration,
        tokens_per_second: Option<f64>,
    ) {
        self.turns = self.turns.saturating_add(1);
        self.tool_calls = self
            .tool_calls
            .saturating_add(turn.tool_results.len() as u64);
        for (sum, tokens) in [
            (&mut self.tokens.input_tokens, turn.usage.input_tokens),
            (&mut self.tokens.output_tokens, turn.usage.output_tokens),
            (
                &mut self.tokens.cached_input_tokens,
                turn.usage.cached_input_tokens,
            ),
            (
                &mut self.tokens.reasoning_tokens,
                turn.usage.reasoning_tokens,
            ),
        ] {
            *sum = sum.saturating_add(tokens);
        }
        self.time = self.time.saturating_add(time);
        self.tokens_per_second = tokens_per_second.or(self.tokens_per_second);
        if turn.context_tokens > 0 {
            self.context = ContextSize::Reported(turn.context_tokens);
        }
    }

    pub(super) fn add_failed_turn(&mut self, time: Duration) {
        self.failed_turns = self.failed_turns.saturating_add(1);
        self.time = self.time.saturating_add(time);
    }

    /// Take over an estimate, because the history has changed since the last request.
    pub(super) fn set_context_tokens(&mut self, tokens: u64) {
        self.context = ContextSize::Estimated(tokens);
    }
}

/// What a transcript consists of.
#[derive(Debug, Default, PartialEq, Eq)]
struct TranscriptCounts {
    messages: u64,
    questions: u64,
    answers: u64,
    tool_calls: u64,
}

impl TranscriptCounts {
    fn of(transcript: &[CanonicalMessage]) -> Self {
        let mut counts = Self {
            messages: transcript.len() as u64,
            ..Self::default()
        };
        for message in transcript {
            match message.role {
                MessageRole::User => counts.questions += 1,
                MessageRole::Assistant => counts.answers += 1,
                MessageRole::System | MessageRole::Developer | MessageRole::Tool => {}
            }
            let calls = message
                .content
                .iter()
                .filter(|block| matches!(block, ContentBlock::ToolCall(_)))
                .count();
            counts.tool_calls = counts.tool_calls.saturating_add(calls as u64);
        }
        counts
    }
}

pub(super) async fn handle_context_command(state: &TuiWorkerState) {
    const CODE: &str = "CONTEXT";
    let Some(live) = &state.active else {
        state.ui.warning(CODE, NO_RUNTIME).await;
        return;
    };
    let stack = &live.stack;
    let window = stack.provider_spec.context_window_tokens.max(1);
    let used = state.usage.context.tokens();
    let source = match state.usage.context {
        ContextSize::Reported(_) => "as the provider counted for the last request",
        ContextSize::Estimated(_) => {
            "an estimate of the conversation, without instructions and tools"
        }
    };
    let counts = TranscriptCounts::of(stack.coordinator.transcript());
    let compaction = if stack.coordinator.active_compacted_transcript().is_some() {
        "the model gets a shortened conversation, the saved one is complete"
    } else {
        "the model gets the whole conversation"
    };
    let lines = [
        format!(
            "Context: {} of {} tokens used ({}), {} left",
            grouped(used),
            grouped(window),
            percentage(used, window),
            grouped(window.saturating_sub(used))
        ),
        format!("  Source        {source}"),
        format!(
            "  Conversation  {}, {} by you",
            counted(counts.messages, "message"),
            grouped(counts.questions)
        ),
        format!("  Compaction    {compaction}"),
        format!(
            "  Tools         {}",
            counted(stack.active_tool_ids.len() as u64, "tool")
        ),
        format!("  Memory        {}", stack.memory_label),
        format!("  Observer      {}", observer_summary(stack)),
        "`/compact` shortens the conversation once it fills 80% of the window.".to_owned(),
    ];
    state.ui.info(CODE, lines.join("\n")).await;
}

pub(super) async fn handle_usage_command(state: &TuiWorkerState) {
    const CODE: &str = "USAGE";
    let Some(live) = &state.active else {
        state.ui.warning(CODE, NO_RUNTIME).await;
        return;
    };
    let usage = &state.usage;
    let counts = TranscriptCounts::of(live.stack.coordinator.transcript());
    let failed = if usage.failed_turns == 0 {
        String::new()
    } else {
        format!(", {} more failed or were cancelled", usage.failed_turns)
    };
    let speed = usage
        .tokens_per_second
        .map_or_default(|speed| format!(", the last one with {speed:.1} tokens per second"));
    let lines = [
        format!("Session: {}", state.session_name()),
        format!("Model: {}", model_name(&live.stack.provider_spec)),
        "Since the session was opened here".to_owned(),
        format!(
            "  Turns         {}{failed}, in {:.1} s{speed}",
            grouped(usage.turns),
            usage.time.as_secs_f64()
        ),
        format!("  Tool calls    {}", grouped(usage.tool_calls)),
        format!(
            "  Input tokens  {}, {} of them from the cache",
            grouped(usage.tokens.input_tokens),
            grouped(usage.tokens.cached_input_tokens)
        ),
        format!(
            "  Output tokens {}, {} of them reasoning",
            grouped(usage.tokens.output_tokens),
            grouped(usage.tokens.reasoning_tokens)
        ),
        "In the whole conversation".to_owned(),
        format!(
            "  {} by you, {} by the model, {}",
            counted(counts.questions, "message"),
            grouped(counts.answers),
            counted(counts.tool_calls, "tool call")
        ),
    ];
    state.ui.info(CODE, lines.join("\n")).await;
}

/// `part` of `whole` in percent, rounded down. A small part is not nothing.
fn percentage(part: u64, whole: u64) -> String {
    let percent = u128::from(part) * 100 / u128::from(whole.max(1));
    if percent == 0 && part > 0 {
        "less than 1%".to_owned()
    } else {
        format!("{percent}%")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_share_of_the_window_is_never_rounded_to_nothing_or_overflows() {
        for (part, whole, text) in [
            (0, 200_000, "0%"),
            (1, 200_000, "less than 1%"),
            (150_000, 200_000, "75%"),
            (300_000, 200_000, "150%"),
            (u64::MAX, u64::MAX, "100%"),
        ] {
            assert_eq!(percentage(part, whole), text);
        }
    }
}
