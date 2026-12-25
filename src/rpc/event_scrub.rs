//! Streaming session-secret redaction for outbound RPC [`EngineEvent`] streams (`R19`, `CS-55`).
//!
//! Ensures session-scoped credentials registered in `ActiveRuntimeStack::redactor` (including
//! arbitrary custom API keys, OAuth tokens, MCP headers, and secrets split across delta chunks)
//! are scrubbed before events reach the JSON-line RPC wire.

#![forbid(unsafe_code)]

use std::mem;

use oms_contracts::{
    ContentBlock, EngineEvent, HostUiRequest, RunId, SessionId, ToolOutcome, TurnId,
};
use oms_security_runtime::StreamingLiteralRedactor;

use crate::runtime_stack::scrub_with_redactor;

/// Stateful per-turn scrubber preserving Verus-verified prefix safety and chunk-split secret
/// redaction across consecutive assistant text and reasoning deltas.
pub(super) struct RpcStreamEventScrubber {
    literal: StreamingLiteralRedactor,
    text_redactor: StreamingLiteralRedactor,
    text_utf8_tail: Vec<u8>,
    text_target: Option<(SessionId, TurnId)>,
    reasoning_redactor: StreamingLiteralRedactor,
    reasoning_utf8_tail: Vec<u8>,
    reasoning_target: Option<(SessionId, RunId, TurnId)>,
}

impl RpcStreamEventScrubber {
    pub(super) fn new(redactor: StreamingLiteralRedactor) -> Self {
        Self {
            text_redactor: redactor.clone(),
            reasoning_redactor: redactor.clone(),
            literal: redactor,
            text_utf8_tail: Vec::new(),
            text_target: None,
            reasoning_utf8_tail: Vec::new(),
            reasoning_target: None,
        }
    }

    /// Scrub `event`, returning zero or more safe events to emit in order.
    pub(super) fn process(&mut self, event: EngineEvent) -> Vec<EngineEvent> {
        let mut out = Vec::new();
        match event {
            EngineEvent::AssistantTextDelta {
                session_id,
                turn_id,
                delta,
            } => {
                let target = (session_id, turn_id);
                if self.text_target.is_some_and(|prev| prev != target) {
                    self.flush_text(&mut out);
                }
                self.text_target = Some(target);
                let scrubbed_bytes = self.text_redactor.push_chunk(delta.as_bytes());
                self.text_utf8_tail.extend_from_slice(&scrubbed_bytes);
                let safe = take_valid_utf8_prefix(&mut self.text_utf8_tail);
                if !safe.is_empty() {
                    out.push(EngineEvent::AssistantTextDelta {
                        session_id,
                        turn_id,
                        delta: safe,
                    });
                }
            }
            EngineEvent::AssistantReasoningDelta {
                session_id,
                run_id,
                turn_id,
                delta,
            } => {
                let target = (session_id, run_id, turn_id);
                if self.reasoning_target.is_some_and(|prev| prev != target) {
                    self.flush_reasoning(&mut out);
                }
                self.reasoning_target = Some(target);
                let scrubbed_bytes = self.reasoning_redactor.push_chunk(delta.as_bytes());
                self.reasoning_utf8_tail.extend_from_slice(&scrubbed_bytes);
                let safe = take_valid_utf8_prefix(&mut self.reasoning_utf8_tail);
                if !safe.is_empty() {
                    out.push(EngineEvent::AssistantReasoningDelta {
                        session_id,
                        run_id,
                        turn_id,
                        delta: safe,
                    });
                }
            }
            event @ (EngineEvent::ToolCallStatus { .. }
            | EngineEvent::TurnCompleted { .. }
            | EngineEvent::TurnFailed { .. }) => {
                self.flush_all(&mut out);
                out.push(scrub_non_delta_event(&self.literal, event));
            }
            other => {
                out.push(scrub_non_delta_event(&self.literal, other));
            }
        }
        out
    }

    /// Flush all held-back streaming lookahead bytes at turn end.
    pub(super) fn finish(&mut self) -> Vec<EngineEvent> {
        let mut out = Vec::new();
        self.flush_all(&mut out);
        out
    }

    fn flush_all(&mut self, out: &mut Vec<EngineEvent>) {
        self.flush_reasoning(out);
        self.flush_text(out);
    }

    fn flush_text(&mut self, out: &mut Vec<EngineEvent>) {
        let finished = mem::replace(&mut self.text_redactor, self.literal.clone()).finish();
        self.text_utf8_tail.extend_from_slice(&finished);
        let remaining = mem::take(&mut self.text_utf8_tail);
        if let Some((session_id, turn_id)) = self.text_target.take() {
            if !remaining.is_empty() {
                out.push(EngineEvent::AssistantTextDelta {
                    session_id,
                    turn_id,
                    delta: String::from_utf8_lossy(&remaining).into_owned(),
                });
            }
        }
    }

    fn flush_reasoning(&mut self, out: &mut Vec<EngineEvent>) {
        let finished = mem::replace(&mut self.reasoning_redactor, self.literal.clone()).finish();
        self.reasoning_utf8_tail.extend_from_slice(&finished);
        let remaining = mem::take(&mut self.reasoning_utf8_tail);
        if let Some((session_id, run_id, turn_id)) = self.reasoning_target.take() {
            if !remaining.is_empty() {
                out.push(EngineEvent::AssistantReasoningDelta {
                    session_id,
                    run_id,
                    turn_id,
                    delta: String::from_utf8_lossy(&remaining).into_owned(),
                });
            }
        }
    }
}

fn take_valid_utf8_prefix(buf: &mut Vec<u8>) -> String {
    let mut out = String::new();
    while !buf.is_empty() {
        match std::str::from_utf8(buf) {
            Ok(valid) => {
                out.push_str(valid);
                buf.clear();
                break;
            }
            Err(err) => {
                let valid_up_to = err.valid_up_to();
                if valid_up_to > 0 {
                    if let Some(prefix) = buf.get(..valid_up_to) {
                        if let Ok(valid) = std::str::from_utf8(prefix) {
                            out.push_str(valid);
                        }
                    }
                }
                if let Some(error_len) = err.error_len() {
                    out.push('\u{FFFD}');
                    let drop_len = valid_up_to.saturating_add(error_len).min(buf.len());
                    buf.drain(..drop_len);
                } else {
                    buf.drain(..valid_up_to.min(buf.len()));
                    break;
                }
            }
        }
    }
    out
}

fn scrub_non_delta_event(redactor: &StreamingLiteralRedactor, event: EngineEvent) -> EngineEvent {
    match event {
        EngineEvent::ToolProgress(mut update) => {
            update.message = scrub_with_redactor(redactor, &update.message);
            EngineEvent::ToolProgress(update)
        }
        EngineEvent::ToolCallFinished {
            session_id,
            turn_id,
            mut result,
        } => {
            result.outcome = match result.outcome {
                ToolOutcome::Completed { mut output } => {
                    for block in &mut output.content_blocks {
                        if let ContentBlock::Text { text } = block {
                            *text = scrub_with_redactor(redactor, text);
                        }
                    }
                    ToolOutcome::Completed { output }
                }
                ToolOutcome::Failed {
                    error_code,
                    message,
                    retryable,
                } => ToolOutcome::Failed {
                    error_code,
                    message: scrub_with_redactor(redactor, &message),
                    retryable,
                },
                ToolOutcome::Denied {
                    reason,
                    hard_denial,
                } => ToolOutcome::Denied {
                    reason: scrub_with_redactor(redactor, &reason),
                    hard_denial,
                },
                ToolOutcome::Cancelled {
                    reason,
                    non_execution_proven,
                } => ToolOutcome::Cancelled {
                    reason: scrub_with_redactor(redactor, &reason),
                    non_execution_proven,
                },
                ToolOutcome::OutcomeUnknown {
                    reason,
                    last_observed_state,
                } => ToolOutcome::OutcomeUnknown {
                    reason: scrub_with_redactor(redactor, &reason),
                    last_observed_state,
                },
            };
            EngineEvent::ToolCallFinished {
                session_id,
                turn_id,
                result,
            }
        }
        EngineEvent::TurnFailed {
            session_id,
            run_id,
            turn_id,
            code,
            message,
        } => EngineEvent::TurnFailed {
            session_id,
            run_id,
            turn_id,
            code: scrub_with_redactor(redactor, &code),
            message: scrub_with_redactor(redactor, &message),
        },
        EngineEvent::HostUiRequested(req) => {
            let scrubbed = match req {
                HostUiRequest::SelectOption {
                    request_id,
                    prompt,
                    options,
                } => HostUiRequest::SelectOption {
                    request_id,
                    prompt: scrub_with_redactor(redactor, &prompt),
                    options: options
                        .into_iter()
                        .map(|option| scrub_with_redactor(redactor, &option))
                        .collect(),
                },
                HostUiRequest::PromptInput {
                    request_id,
                    prompt,
                    placeholder,
                } => HostUiRequest::PromptInput {
                    request_id,
                    prompt: scrub_with_redactor(redactor, &prompt),
                    placeholder: placeholder.map(|text| scrub_with_redactor(redactor, &text)),
                },
                HostUiRequest::Notify {
                    request_id,
                    title,
                    body,
                } => HostUiRequest::Notify {
                    request_id,
                    title: scrub_with_redactor(redactor, &title),
                    body: scrub_with_redactor(redactor, &body),
                },
            };
            EngineEvent::HostUiRequested(scrubbed)
        }
        EngineEvent::Warning { code, message } => EngineEvent::Warning {
            code,
            message: scrub_with_redactor(redactor, &message),
        },
        EngineEvent::Error { code, message } => EngineEvent::Error {
            code,
            message: scrub_with_redactor(redactor, &message),
        },
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use oms_contracts::{LogicalCallId, ToolOutput, ToolResultBlock};
    use oms_security_runtime::{ProtectedSecret, StreamingLiteralRedactor};

    use super::*;

    #[test]
    fn rpc_event_scrubber_redacts_split_custom_session_secret_and_tool_outputs() {
        let secret = "opaque-custom-session-token-987654321";
        let redactor = StreamingLiteralRedactor::with_default_limit(vec![ProtectedSecret::new(
            "custom-token",
            secret.as_bytes().to_vec(),
            b"[REDACTED]".to_vec(),
        )])
        .unwrap();
        let mut scrubber = RpcStreamEventScrubber::new(redactor);
        let sid = SessionId::new(1);
        let run_id = RunId::new(1);
        let turn_id = TurnId::new(1);

        let mut emitted = Vec::new();
        emitted.extend(scrubber.process(EngineEvent::AssistantTextDelta {
            session_id: sid,
            turn_id,
            delta: "prefix opaque-custom-".to_owned(),
        }));
        emitted.extend(scrubber.process(EngineEvent::AssistantTextDelta {
            session_id: sid,
            turn_id,
            delta: "session-token-987654321 suffix".to_owned(),
        }));
        emitted.extend(scrubber.process(EngineEvent::ToolCallFinished {
            session_id: sid,
            turn_id,
            result: ToolResultBlock {
                logical_call_id: LogicalCallId::new(1),
                provider_call_id: None,
                provider_item_id: None,
                tool_name: "shell".to_owned(),
                outcome: ToolOutcome::Completed {
                    output: ToolOutput::text(format!("leaked: {secret}")),
                },
            },
        }));
        emitted.extend(scrubber.process(EngineEvent::TurnFailed {
            session_id: sid,
            run_id,
            turn_id,
            code: "err".to_owned(),
            message: format!("boom {secret}"),
        }));
        emitted.extend(scrubber.finish());

        let combined_text: String = emitted
            .iter()
            .filter_map(|ev| match ev {
                EngineEvent::AssistantTextDelta { delta, .. } => Some(delta.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(combined_text, "prefix [REDACTED] suffix");

        let serialized = serde_json::to_string(&emitted).unwrap();
        assert!(
            !serialized.contains(secret),
            "custom session secret leaked into RPC events: {serialized}"
        );
        assert!(serialized.contains("[REDACTED]"));
    }
}
