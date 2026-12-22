//! Redaction of the events that go to the client.

use oms_contracts::{ContentBlock, EngineEvent, HostUiRequest, ToolOutcome};
use oms_security_runtime::StreamingLiteralRedactor;

use crate::runtime_stack::scrub_with_redactor;

pub(super) fn scrub_engine_event(
    redactor: &StreamingLiteralRedactor,
    event: EngineEvent,
) -> EngineEvent {
    match event {
        EngineEvent::AssistantTextDelta {
            session_id,
            turn_id,
            delta,
        } => EngineEvent::AssistantTextDelta {
            session_id,
            turn_id,
            delta: scrub_with_redactor(redactor, &delta),
        },
        EngineEvent::AssistantReasoningDelta {
            session_id,
            run_id,
            turn_id,
            delta,
        } => EngineEvent::AssistantReasoningDelta {
            session_id,
            run_id,
            turn_id,
            delta: scrub_with_redactor(redactor, &delta),
        },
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
