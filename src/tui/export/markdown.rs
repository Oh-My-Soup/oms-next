//! A conversation as a Markdown document.

use oms_contracts::{
    BranchId, CanonicalMessage, ContentBlock, MessageRole, SessionId, ToolCallSpec, ToolOutcome,
    ToolResultBlock,
};

/// What the document says about the session.
pub(super) struct DocumentHead {
    pub(super) session_id: SessionId,
    pub(super) branch_id: BranchId,
    pub(super) title: Option<String>,
    pub(super) model: Option<String>,
}

/// Write every message that the user has seen. Instructions for the model are left out.
pub(super) fn render(head: &DocumentHead, messages: &[CanonicalMessage]) -> String {
    let session = head.session_id.as_u64();
    let title = match &head.title {
        Some(title) => format!("{title} (session #{session})"),
        None => format!("Session #{session}"),
    };
    let mut parts = vec![format!("# {title}")];
    let mut facts = format!(
        "- Branch: {}\n- Messages: {}",
        head.branch_id.as_u64(),
        messages.len()
    );
    if let Some(model) = &head.model {
        facts.push_str("\n- Model: ");
        facts.push_str(model);
    }
    parts.push(facts);

    let mut speaker = None;
    for message in messages {
        let heading = match message.role {
            MessageRole::User => "## User",
            MessageRole::Assistant | MessageRole::Tool => "## Assistant",
            MessageRole::System | MessageRole::Developer => continue,
        };
        // An answer can go on after the results of its tools.
        if speaker != Some(heading) || message.role == MessageRole::User {
            parts.push(heading.to_owned());
            speaker = Some(heading);
        }
        parts.extend(message.content.iter().filter_map(render_block));
    }
    let mut document = parts.join("\n\n");
    document.push('\n');
    document
}

fn render_block(block: &ContentBlock) -> Option<String> {
    let text = match block {
        ContentBlock::Text { text } => text.trim_end().to_owned(),
        ContentBlock::Reasoning { text, .. } if text.trim().is_empty() => return None,
        ContentBlock::Reasoning { text, .. } => format!(
            "<details>\n<summary>Reasoning</summary>\n\n{}\n\n</details>",
            text.trim()
        ),
        ContentBlock::ToolCall(call) => render_call(call),
        ContentBlock::ToolResult(result) => render_result(result),
        ContentBlock::ImageRef { media_type, .. } => format!("*[image: {media_type}]*"),
        ContentBlock::ArtifactRef {
            media_type, label, ..
        } => format!(
            "*[artifact: {}]*",
            label.as_deref().unwrap_or(media_type.as_str())
        ),
        ContentBlock::Redacted { reason, .. } => format!("*[redacted: {reason}]*"),
    };
    (!text.is_empty()).then_some(text)
}

fn render_call(call: &ToolCallSpec) -> String {
    let arguments = serde_json::to_string_pretty(&call.arguments_json)
        .unwrap_or_else(|_| call.arguments_json.to_string());
    format!(
        "**Tool call: `{}`**\n\n{}",
        call.tool_name,
        fenced("json", &arguments)
    )
}

fn render_result(result: &ToolResultBlock) -> String {
    let (state, text) = match &result.outcome {
        ToolOutcome::Completed { output } => (
            if output.is_error { "error" } else { "result" },
            output
                .content_blocks
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.clone()),
                    other => render_block(other),
                })
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        ToolOutcome::Failed { message, .. } => ("failed", message.clone()),
        ToolOutcome::Denied { reason, .. } => ("denied", reason.clone()),
        ToolOutcome::Cancelled { reason, .. } => ("cancelled", reason.clone()),
        ToolOutcome::OutcomeUnknown { reason, .. } => ("outcome unknown", reason.clone()),
    };
    let heading = format!("**`{}`: {state}**", result.tool_name);
    if text.trim().is_empty() {
        heading
    } else {
        format!("{heading}\n\n{}", fenced("text", &text))
    }
}

/// A code block whose fence is longer than every row of backticks in `text`, so that the text
/// cannot end it.
fn fenced(language: &str, text: &str) -> String {
    let mut longest = 0usize;
    let mut run = 0usize;
    for character in text.chars() {
        run = if character == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat(longest.saturating_add(1).max(3));
    format!("{fence}{language}\n{}\n{fence}", text.trim_end())
}

#[cfg(test)]
mod tests {
    use oms_contracts::{ExecutionOwner, LogicalCallId, ToolOutput, TurnId};
    use serde_json::json;

    use super::*;

    fn message(role: MessageRole, content: Vec<ContentBlock>) -> CanonicalMessage {
        CanonicalMessage {
            entry_id: 1,
            parent_entry_id: None,
            turn_id: TurnId::new(1),
            role,
            content,
            created_at_unix_ms: 0,
            injection_receipts: Vec::new(),
        }
    }

    fn text(text: &str) -> ContentBlock {
        ContentBlock::Text {
            text: text.to_owned(),
        }
    }

    #[test]
    fn a_document_has_the_conversation_and_no_instructions() {
        let call = ContentBlock::ToolCall(ToolCallSpec {
            logical_call_id: LogicalCallId::new(1),
            provider_call_id: None,
            provider_item_id: None,
            execution_owner: ExecutionOwner::Host,
            tool_name: "read_file".to_owned(),
            arguments_json: json!({ "path": "a.md" }),
        });
        let result = ContentBlock::ToolResult(ToolResultBlock {
            logical_call_id: LogicalCallId::new(1),
            provider_call_id: None,
            provider_item_id: None,
            tool_name: "read_file".to_owned(),
            outcome: ToolOutcome::Completed {
                output: ToolOutput::text("```rust\nfn main() {}\n```\n## User\n"),
            },
        });
        let document = render(
            &DocumentHead {
                session_id: SessionId::new(3),
                branch_id: BranchId::new(2),
                title: Some("Parser".to_owned()),
                model: None,
            },
            &[
                message(MessageRole::System, vec![text("be brief")]),
                message(MessageRole::User, vec![text("What is in a.md?\n")]),
                message(
                    MessageRole::Assistant,
                    vec![
                        ContentBlock::Reasoning {
                            text: "I must look.".to_owned(),
                            signature: None,
                        },
                        call,
                    ],
                ),
                message(MessageRole::Tool, vec![result]),
                message(MessageRole::Assistant, vec![text("Some code.")]),
            ],
        );
        assert_eq!(
            document,
            "# Parser (session #3)\n\n- Branch: 2\n- Messages: 5\n\n\
             ## User\n\nWhat is in a.md?\n\n\
             ## Assistant\n\n\
             <details>\n<summary>Reasoning</summary>\n\nI must look.\n\n</details>\n\n\
             **Tool call: `read_file`**\n\n```json\n{\n  \"path\": \"a.md\"\n}\n```\n\n\
             **`read_file`: result**\n\n````text\n```rust\nfn main() {}\n```\n## User\n````\n\n\
             Some code.\n"
        );
    }
}
