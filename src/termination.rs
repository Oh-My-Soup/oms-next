//! Waits for the event that ends a session: a signal, or on Windows a console control event.
//!
//! Shell commands run in their own process group, so terminal signals do not reach them. The
//! commands `tui`, `run` and `acp` cancel the turn on these events, which ends its commands.

#[cfg(feature = "frontend-tui")]
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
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

/// Like [`interrupted`], except `SIGINT` (or Windows `Ctrl+C`) is ignored while `editor_active` is
/// `true` so pressing `Ctrl+C` inside a foreground `$VISUAL`/`$EDITOR` child does not kill the
/// parent `oms-next` TUI process. `SIGTERM` and `SIGHUP` still terminate immediately.
#[cfg(feature = "frontend-tui")]
pub(crate) async fn interrupted_unless_editor_active(editor_active: Arc<AtomicBool>) -> String {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        let mut interrupt = match signal(SignalKind::interrupt()) {
            Ok(sig) => sig,
            Err(error) => return format!("failed to install SIGINT handler: {error}"),
        };
        let mut terminate = match signal(SignalKind::terminate()) {
            Ok(sig) => sig,
            Err(error) => return format!("failed to install SIGTERM handler: {error}"),
        };
        let mut hangup = match signal(SignalKind::hangup()) {
            Ok(sig) => sig,
            Err(error) => return format!("failed to install SIGHUP handler: {error}"),
        };

        loop {
            tokio::select! {
                Some(()) = interrupt.recv() => {
                    if !editor_active.load(Ordering::SeqCst) {
                        return "interrupted".to_owned();
                    }
                }
                Some(()) = terminate.recv() => return "interrupted".to_owned(),
                Some(()) = hangup.recv() => return "interrupted".to_owned(),
            }
        }
    }

    #[cfg(windows)]
    {
        use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close, ctrl_logoff, ctrl_shutdown};

        let mut interrupt = match ctrl_c() {
            Ok(sig) => sig,
            Err(error) => return format!("failed to install Ctrl+C handler: {error}"),
        };
        let mut interrupt_group = match ctrl_break() {
            Ok(sig) => sig,
            Err(error) => return format!("failed to install Ctrl+Break handler: {error}"),
        };
        let mut close = match ctrl_close() {
            Ok(sig) => sig,
            Err(error) => return format!("failed to install console close handler: {error}"),
        };
        let mut logoff = match ctrl_logoff() {
            Ok(sig) => sig,
            Err(error) => return format!("failed to install logoff handler: {error}"),
        };
        let mut shutdown = match ctrl_shutdown() {
            Ok(sig) => sig,
            Err(error) => return format!("failed to install shutdown handler: {error}"),
        };

        loop {
            tokio::select! {
                Some(()) = interrupt.recv() => {
                    if !editor_active.load(Ordering::SeqCst) {
                        return "interrupted".to_owned();
                    }
                }
                Some(()) = interrupt_group.recv() => return "interrupted".to_owned(),
                Some(()) = close.recv() => return "interrupted".to_owned(),
                Some(()) = logoff.recv() => return "interrupted".to_owned(),
                Some(()) = shutdown.recv() => return "interrupted".to_owned(),
            }
        }
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = editor_active;
        interrupted().await
    }
}

#[cfg(test)]
mod tests {
    #[cfg(all(unix, feature = "frontend-tui"))]
    #[test]
    fn editor_active_flag_shields_sigint_and_resumes_interruption_when_cleared() {
        use std::{
            process::Command,
            sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            },
            time::Duration,
        };

        use super::interrupted_unless_editor_active;

        const PROBE_ENV: &str = "OMS_NEXT_TEST_EDITOR_SIGINT_PROBE";
        if std::env::var_os(PROBE_ENV).is_some() {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build test runtime");
            rt.block_on(async {
                let flag = Arc::new(AtomicBool::new(true));
                let mut waiter = tokio::spawn(interrupted_unless_editor_active(Arc::clone(&flag)));
                tokio::time::sleep(Duration::from_millis(25)).await;

                let pid = std::process::id().to_string();
                let status = Command::new("kill")
                    .args(["-INT", &pid])
                    .status()
                    .expect("invoke kill -INT while active");
                assert!(status.success());
                assert!(
                    tokio::time::timeout(Duration::from_millis(80), &mut waiter)
                        .await
                        .is_err(),
                    "SIGINT must be ignored while editor_active is true"
                );

                flag.store(false, Ordering::SeqCst);
                let status2 = Command::new("kill")
                    .args(["-INT", &pid])
                    .status()
                    .expect("invoke kill -INT after clearing");
                assert!(status2.success());
                let msg = tokio::time::timeout(Duration::from_secs(2), waiter)
                    .await
                    .expect("waiter should resolve after clearing editor_active")
                    .expect("waiter task should not panic");
                assert_eq!(msg, "interrupted");
            });
            return;
        }

        let output = Command::new(std::env::current_exe().expect("test exe path"))
            .args([
                "--exact",
                "termination::tests::editor_active_flag_shields_sigint_and_resumes_interruption_when_cleared",
                "--nocapture",
            ])
            .env(PROBE_ENV, "1")
            .output()
            .expect("spawn SIGINT probe subprocess");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "stdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
