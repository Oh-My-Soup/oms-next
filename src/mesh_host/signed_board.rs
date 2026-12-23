//! The board for a subagent, which writes there under its own name whatever it says about itself.

use std::sync::Arc;

use async_trait::async_trait;
use oms_contracts::{
    CapabilitySpec, ConflictFootprint, ToolDescriptor, ToolInvocation, ToolOutput,
};
use oms_sdk::{SdkError, Tool, ToolExecutionContext};
use oms_tool_board::BOARD_TOOL_ID;
use serde_json::Value;

use crate::tools::BoardIdentity;

/// Everything else in a call that says or proves who is writing.
const OTHER_IDENTITY_FIELDS: [&str; 12] = [
    "secret_key_hex",
    "secretKeyHex",
    "public_key_hex",
    "publicKeyHex",
    "signature_hex",
    "signatureHex",
    "signed_payload",
    "signedPayload",
    "claimed_handle",
    "claimedHandle",
    "agentName",
    "tripcodeSeed",
];

/// The board for one agent, which can neither forget nor choose who it is.
struct SignedBoard {
    tool: Arc<dyn Tool>,
    identity: BoardIdentity,
}

/// `tool`, which uses `identity` in every call if it is the board.
pub(crate) fn sign_board(tool: Arc<dyn Tool>, identity: &BoardIdentity) -> Arc<dyn Tool> {
    if tool.descriptor().tool_id == BOARD_TOOL_ID {
        Arc::new(SignedBoard {
            tool,
            identity: identity.clone(),
        })
    } else {
        tool
    }
}

#[async_trait]
impl Tool for SignedBoard {
    fn descriptor(&self) -> ToolDescriptor {
        self.tool.descriptor()
    }

    fn invocation_capabilities(&self, arguments: &Value) -> Result<Vec<CapabilitySpec>, SdkError> {
        self.tool.invocation_capabilities(arguments)
    }

    fn invocation_footprint(&self, arguments: &Value) -> Option<ConflictFootprint> {
        self.tool.invocation_footprint(arguments)
    }

    async fn execute(
        &self,
        mut invocation: ToolInvocation,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, SdkError> {
        if let Value::Object(arguments) = &mut invocation.arguments_json {
            for field in OTHER_IDENTITY_FIELDS {
                arguments.remove(field);
            }
            arguments.insert("agent_name".to_owned(), self.identity.name().into());
            arguments.insert("tripcode_seed".to_owned(), self.identity.seed().into());
        }
        self.tool.execute(invocation, ctx).await
    }
}
