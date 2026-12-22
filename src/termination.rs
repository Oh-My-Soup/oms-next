//! Waits for the event that ends a session: a signal, or on Windows a console control event.
//!
//! Shell commands run in their own process group, so terminal signals do not reach them. The
//! commands `tui`, `run` and `acp` cancel the turn on these events, which ends its commands.

use std::time::Duration;

use oms_platform_user::Termination;

/// Longest wait for a cancelled turn to end. Windows ends the program about five seconds after its
/// window was closed, and the session has to be saved in the rest of that time.
pub(crate) const CANCELLED_TURN_LIMIT: Duration =
    Duration::from_secs(if cfg!(windows) { 1 } else { 3 });

/// Waits for an event that ends the program and returns the error to report for the ended session.
///
/// A signal that was already ignored at startup, for example under `nohup`, stays ignored. Returns
/// at once if a signal handler cannot be installed.
pub(crate) async fn interrupted() -> String {
    match Termination::listen() {
        Ok(mut termination) => {
            termination.received().await;
            "interrupted".to_owned()
        }
        Err(error) => format!("failed to install signal handler: {error}"),
    }
}
