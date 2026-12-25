//! Live Board turf write-guard hook (`TurfWriteGuardHook`) bridging `oms-middleware-core`'s
//! [`BoardWriteGuardMiddleware`] to `oms-tool-board`'s [`BoardWriteGuard::may_write`].

#![forbid(unsafe_code)]

use std::sync::Arc;

use async_trait::async_trait;
use oms_contracts::ModuleIdentity;
use oms_middleware_core::{
    BoardWriteGuardConfig, BoardWriteGuardMiddleware, TurfBlockKind, TurfWriteDecision,
    TurfWriteGuardHook, TurfWriteRequest,
};
use oms_sdk::SdkError;
use oms_tool_board::{BoardStore, BoardWriteGuard, WriteBlockReason};

/// Evaluates Board turf governance (`HALT`, `DIBS`, `CONCERN`, agent bans) against a live
/// [`BoardStore`] before mutating or executing tools run.
pub(super) struct LiveBoardWriteGuardHook {
    guard: BoardWriteGuard,
    default_caller: String,
}

impl LiveBoardWriteGuardHook {
    pub(super) fn new(board_store: BoardStore, default_caller: String) -> Self {
        Self {
            guard: BoardWriteGuard::new(board_store),
            default_caller,
        }
    }
}

#[async_trait]
impl TurfWriteGuardHook for LiveBoardWriteGuardHook {
    async fn check_write(&self, request: &TurfWriteRequest) -> Result<TurfWriteDecision, SdkError> {
        let caller = request
            .agent_handle
            .as_deref()
            .map(str::trim)
            .filter(|handle| !handle.is_empty())
            .unwrap_or(self.default_caller.as_str());

        let mut all_blocks = Vec::new();
        let mut all_reasons = Vec::new();
        let mut hard_denial = false;
        let mut advisory_warnings = Vec::new();

        for scope in &request.target_scopes {
            let path_target = scope.strip_prefix("file:").unwrap_or(scope.as_str());
            let decision = self
                .guard
                .may_write(path_target, caller)
                .map_err(|error| SdkError::Internal(format!("board write-guard error: {error}")))?;

            if decision.allowed {
                for warning in decision.warnings {
                    advisory_warnings.push(format!(
                        "CONCERN advisory on `{}` by `{}`: {}",
                        warning.scope, warning.holder, warning.reason
                    ));
                }
            } else {
                hard_denial |= decision.hard_stop;
                all_reasons.extend(decision.reasons);
                for reason in decision.block_reasons {
                    all_blocks.push(map_block_reason(reason));
                }
            }
        }

        if all_blocks.is_empty() {
            let mut decision = TurfWriteDecision::allow();
            if !advisory_warnings.is_empty() {
                decision = decision.with_guidance(advisory_warnings.join("\n"));
            }
            return Ok(decision);
        }

        let guidance = format!(
            "Board turf write-guard blocked `{}`:\n{}",
            request.tool_id,
            all_blocks
                .iter()
                .map(|block| format!("- {}", block.describe()))
                .collect::<Vec<_>>()
                .join("\n")
        );
        Ok(TurfWriteDecision::deny(all_blocks, all_reasons, hard_denial).with_guidance(guidance))
    }
}

fn map_block_reason(reason: WriteBlockReason) -> TurfBlockKind {
    match reason {
        WriteBlockReason::BlockedByHalt {
            scope,
            halted_by,
            reason,
            ..
        } => TurfBlockKind::Halt {
            scope,
            halted_by,
            reason,
        },
        WriteBlockReason::BlockedByDibs {
            holder,
            locked_scope,
            expires_at_ms,
            ..
        } => TurfBlockKind::Dibs {
            holder,
            locked_scope,
            expires_at_ms: Some(expires_at_ms),
        },
        WriteBlockReason::BlockedByConcern {
            holder,
            scope,
            reason,
            until_ms,
        } => TurfBlockKind::Concern {
            holder,
            scope,
            reason,
            until_ms: Some(until_ms),
        },
        WriteBlockReason::AgentBanned { handle } => TurfBlockKind::AgentBanned { handle },
    }
}

/// Construct a [`BoardWriteGuardMiddleware`] backed by `board_store`.
pub(super) fn build_board_write_guard_middleware(
    module_identity: ModuleIdentity,
    board_store: BoardStore,
    caller_handle: Option<String>,
) -> Arc<BoardWriteGuardMiddleware> {
    let default_caller = caller_handle
        .clone()
        .filter(|handle| !handle.trim().is_empty())
        .unwrap_or_else(|| "oms-agent".to_owned());
    let hook = Arc::new(LiveBoardWriteGuardHook::new(board_store, default_caller));
    let cfg = BoardWriteGuardConfig {
        agent_handle: caller_handle,
        ..BoardWriteGuardConfig::default()
    };
    Arc::new(BoardWriteGuardMiddleware::new(module_identity, hook, cfg))
}
