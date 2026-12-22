//! Waits for the signals that end a session.
//!
//! Shell commands run in their own process group, so terminal signals do not reach them. The
//! commands `tui`, `run` and `acp` cancel the turn on these signals, which ends its commands.

use std::{fs, future::pending};

use tokio::signal::unix::{Signal, SignalKind, signal};

/// Waits for SIGINT, SIGTERM or SIGHUP and returns the error to report for the ended session.
///
/// A signal that was already ignored at startup, for example under `nohup`, stays ignored. Returns
/// at once if a signal handler cannot be installed.
pub async fn interrupted() -> String {
    // Read before the first handler is installed, which would clear the mask.
    let ignored = ignored_signals();
    let listen = |kind: SignalKind| {
        if is_ignored(ignored, kind) {
            return Ok(None);
        }
        signal(kind)
            .map(Some)
            .map_err(|error| format!("failed to install signal handler: {error}"))
    };
    let (mut interrupt, mut terminate, mut hangup) = match (
        listen(SignalKind::interrupt()),
        listen(SignalKind::terminate()),
        listen(SignalKind::hangup()),
    ) {
        (Ok(interrupt), Ok(terminate), Ok(hangup)) => (interrupt, terminate, hangup),
        (Err(message), _, _) | (_, Err(message), _) | (_, _, Err(message)) => return message,
    };
    tokio::select! {
        () = received(&mut interrupt) => {}
        () = received(&mut terminate) => {}
        () = received(&mut hangup) => {}
    }
    "interrupted".to_owned()
}

/// Waits for the signal, or forever if it is ignored.
async fn received(listener: &mut Option<Signal>) {
    match listener {
        Some(listener) => {
            listener.recv().await;
        }
        None => pending().await,
    }
}

/// The mask of ignored signals of this process. Empty if it cannot be read.
fn ignored_signals() -> u64 {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| parse_ignored_signals(&status))
        .unwrap_or(0)
}

fn parse_ignored_signals(status: &str) -> Option<u64> {
    let mask = status
        .lines()
        .find_map(|line| line.strip_prefix("SigIgn:"))?;
    u64::from_str_radix(mask.trim(), 16).ok()
}

/// Bit 0 of the mask stands for signal 1.
fn is_ignored(mask: u64, kind: SignalKind) -> bool {
    u32::try_from(kind.as_raw_value() - 1)
        .ok()
        .and_then(|bit| mask.checked_shr(bit))
        .is_some_and(|rest| rest & 1 == 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignored_signals_are_read_from_the_process_status() {
        let status =
            "SigBlk:\t0000000000000002\nSigIgn:\t0000000000001001\nSigCgt:\t0000000000004002\n";
        let mask = parse_ignored_signals(status).unwrap();
        assert!(is_ignored(mask, SignalKind::hangup()));
        assert!(!is_ignored(mask, SignalKind::interrupt()));
        assert!(!is_ignored(mask, SignalKind::terminate()));
        assert_eq!(parse_ignored_signals("Name:\toms-next\n"), None);
    }
}
