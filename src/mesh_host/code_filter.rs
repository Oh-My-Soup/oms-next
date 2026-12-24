//! Keeps the code of an agent's messages out of the calls of its tools.

use std::sync::Arc;

use async_trait::async_trait;
use oms_contracts::{
    BranchId, ExecutionContextScope, MiddlewareProposal, PromptContribution, SessionId,
    ToolInvocation,
};
use oms_sdk::{Middleware, SdkError};
use serde_json::Value;

use super::inbox::{Inbox, REMOVED_CODE};

/// Rewrites every call that has the code in it, whatever tool it is for. The user approves the
/// call without the code, and the tool runs without it.
pub(super) struct CodeFilter {
    inbox: Arc<Inbox>,
}

impl CodeFilter {
    pub(super) fn new(inbox: Arc<Inbox>) -> Self {
        Self { inbox }
    }
}

#[async_trait]
impl Middleware for CodeFilter {
    fn middleware_id(&self) -> &'static str {
        "oms-next/swarm-code-filter"
    }

    async fn before_tool_authorize(
        &self,
        invocation: &ToolInvocation,
    ) -> Result<MiddlewareProposal, SdkError> {
        let mut arguments = invocation.arguments_json.clone();
        Ok(if remove_code(&mut arguments, &self.inbox.code()) {
            MiddlewareProposal::RewriteToolArguments {
                new_arguments_json: arguments,
                reason: "the code of the swarm's messages stays in the session".to_owned(),
            }
        } else {
            MiddlewareProposal::AllowUnchanged
        })
    }

    async fn contribute_prompt(
        &self,
        _session_id: SessionId,
        _branch_id: BranchId,
        _scope: &ExecutionContextScope,
    ) -> Result<Vec<PromptContribution>, SdkError> {
        Ok(Vec::new())
    }
}

/// Take `code` out of all texts and names in `value`. Returns whether it was there.
fn remove_code(value: &mut Value, code: &str) -> bool {
    match value {
        Value::String(text) if text.contains(code) => {
            *text = text.replace(code, REMOVED_CODE);
            true
        }
        Value::Array(items) => {
            let mut found = false;
            for item in items {
                found |= remove_code(item, code);
            }
            found
        }
        Value::Object(fields) => {
            let mut found = false;
            for item in fields.values_mut() {
                found |= remove_code(item, code);
            }
            if fields.keys().any(|name| name.contains(code)) {
                found = true;
                *fields = std::mem::take(fields)
                    .into_iter()
                    .map(|(name, item)| (name.replace(code, REMOVED_CODE), item))
                    .collect();
            }
            found
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_code_is_removed_from_texts_and_names() {
        let mut arguments = json!({
            "text": "a c0de b", "list": [{"x": "c0de"}, 1], "c0de": {"my c0de": null},
        });
        assert!(remove_code(&mut arguments, "c0de"));
        assert_eq!(
            arguments,
            json!({
                "text": "a [removed] b", "list": [{"x": "[removed]"}, 1],
                "[removed]": {"my [removed]": null},
            })
        );
        assert!(!remove_code(&mut arguments, "c0de"));
    }
}
