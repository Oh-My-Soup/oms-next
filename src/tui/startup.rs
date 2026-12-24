//! Opening a session: the first one at the start, and any other while no model can run.

use tokio::sync::watch;

use super::{
    TuiWorkerState,
    stack_switch::{
        SessionTarget, StackChange, StackStart, hot_swap_stack, show_no_runtime,
        show_opened_session, start_stack,
    },
};
use crate::modules::{all_module_entries, compiled_module_features};

/// How a session was opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Opening {
    /// The agent can go on with it.
    Running,
    /// Its history is shown, but no model runs.
    HistoryOnly,
    /// It was not opened, and the user has been told why.
    Failed,
    /// The program is ending.
    ShuttingDown,
}

/// Open a session, in place of the one that is open. With `--offline` no model starts for it.
pub(super) async fn open_session(
    state: &mut TuiWorkerState,
    target: SessionTarget,
    notice_code: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Opening {
    let opening = if state.active.is_some() {
        let change = StackChange::session(state, target);
        match hot_swap_stack(state, change, notice_code, shutdown_rx).await {
            StackStart::Running => Opening::Running,
            StackStart::Failed(_) => Opening::Failed,
            StackStart::ShuttingDown => Opening::ShuttingDown,
        }
    } else if state.offline {
        open_without_runtime(state, target).await;
        Opening::HistoryOnly
    } else {
        open_first_session(state, target, shutdown_rx).await
    };
    state.missed_session = opening == Opening::Failed;
    opening
}

/// Start the first runtime. If it does not start, the user learns what is missing.
pub(super) async fn open_first_session(
    state: &mut TuiWorkerState,
    target: SessionTarget,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Opening {
    let change = StackChange::session(state, target);
    match start_stack(state, change, shutdown_rx).await {
        StackStart::Running => Opening::Running,
        StackStart::ShuttingDown => Opening::ShuttingDown,
        StackStart::Failed(reason) => {
            let setup = setup_text(&reason);
            state.offline_reason = Some(reason);
            open_without_runtime(state, target).await;
            state.ui.warning("SETUP", setup).await;
            Opening::HistoryOnly
        }
    }
}

/// Show the history of a session. The next runtime goes on with it.
pub(super) async fn open_without_runtime(state: &mut TuiWorkerState, target: SessionTarget) {
    target.select(&mut state.opts);
    if target != SessionTarget::Keep {
        show_opened_session(state).await;
    }
    show_no_runtime(state).await;
}

fn setup_text(reason: &str) -> String {
    let compiled = compiled_module_features();
    let names = if compiled.is_empty() {
        "core-only".to_owned()
    } else {
        compiled.join(", ")
    };
    format!(
        "{reason}\nCompiled modules ({} of {}): {names}\nNext: run `oms-next init`, or `oms-next module enable provider-anthropic && oms-next module apply`, or `/provider`.",
        compiled.len(),
        all_module_entries().len(),
    )
}
