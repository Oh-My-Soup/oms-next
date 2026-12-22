//! Counts of the events that the trajectory observer lost, and the file that keeps the counts of
//! the last session for `oms-next doctor`.

#[cfg(feature = "observer-observational")]
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fmt, fs, path::Path};

#[cfg(feature = "observer-observational")]
use oms_contracts::SessionId;
#[cfg(feature = "observer-observational")]
use oms_observer_observational::ObserverMetricsSnapshot;
use oms_platform_user::canonicalize;
#[cfg(feature = "observer-observational")]
use oms_runtime::ObserverLosses;
use serde::{Deserialize, Serialize};

use crate::config::write_private_file;

const LOSSES_FILE: &str = "observer-losses.json";

/// Events of one session that never reached the observer's server, by cause.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ObserverLossReport {
    pub session_id: u64,
    pub recorded_at_unix_ms: u64,
    /// The observer did not take the event in time, or answered with an error.
    pub not_accepted: u64,
    /// The outbox was full.
    pub overflow: u64,
    /// The server refused the event.
    pub rejected: u64,
    /// The event came after the observer was closed.
    pub closed: u64,
    /// The server had not acknowledged the event when the program stopped waiting.
    pub unacknowledged: u64,
    /// The event could not be encoded.
    pub unencodable: u64,
}

impl ObserverLossReport {
    #[cfg(feature = "observer-observational")]
    pub(super) fn new(
        session_id: SessionId,
        runtime: ObserverLosses,
        metrics: &ObserverMetricsSnapshot,
    ) -> Self {
        Self {
            session_id: session_id.as_u64(),
            recorded_at_unix_ms: now_unix_ms(),
            not_accepted: runtime.timed_out.saturating_add(runtime.failed),
            overflow: metrics.dropped_overflow,
            rejected: metrics.dropped_rejected,
            closed: metrics.dropped_closed,
            unacknowledged: metrics.dropped_shutdown,
            unencodable: metrics.dropped_unencodable,
        }
    }

    fn causes(&self) -> [(&'static str, u64); 6] {
        [
            ("not accepted in time", self.not_accepted),
            ("outbox full", self.overflow),
            ("refused by the server", self.rejected),
            ("after the observer closed", self.closed),
            ("not acknowledged at exit", self.unacknowledged),
            ("not encodable", self.unencodable),
        ]
    }

    /// All lost events.
    fn total(&self) -> u64 {
        self.causes()
            .iter()
            .fold(0_u64, |sum, (_, count)| sum.saturating_add(*count))
    }

    /// Text for the user, or `None` if nothing was lost.
    pub(crate) fn notice(&self) -> Option<String> {
        (self.total() > 0).then(|| format!("Trajectory observer: {self}."))
    }

    /// Keep this report for `oms-next doctor`.
    pub(in crate::runtime_stack) fn save(&self, data_dir: &Path) -> Result<(), String> {
        let text = serde_json::to_vec(self)
            .map_err(|error| format!("failed formatting the observer losses: {error}"))?;
        // The file writer refuses to write inside a symlinked directory.
        let real_dir = canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
        write_private_file(&real_dir.join(LOSSES_FILE), &text)
            .map_err(|error| format!("failed saving the observer losses: {error}"))
    }
}

impl fmt::Display for ObserverLossReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let total = self.total();
        let noun = if total == 1 { "event" } else { "events" };
        write!(f, "{total} {noun} lost")?;
        let mut separator = " (";
        for (cause, count) in self.causes() {
            if count > 0 {
                write!(f, "{separator}{count} {cause}")?;
                separator = ", ";
            }
        }
        if separator == ", " {
            f.write_str(")")?;
        }
        Ok(())
    }
}

/// The report of the last session in `data_dir` that had an observer with a server.
pub(crate) fn last_observer_losses(data_dir: &Path) -> Option<ObserverLossReport> {
    let text = fs::read(data_dir.join(LOSSES_FILE)).ok()?;
    serde_json::from_slice(&text).ok()
}

#[cfg(feature = "observer-observational")]
#[expect(
    clippy::cast_possible_truncation,
    reason = "milliseconds since the Unix epoch fit in u64 for hundreds of millions of years"
)]
fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> ObserverLossReport {
        ObserverLossReport {
            session_id: 7,
            recorded_at_unix_ms: 1,
            not_accepted: 0,
            overflow: 3,
            rejected: 0,
            closed: 0,
            unacknowledged: 2,
            unencodable: 0,
        }
    }

    #[test]
    fn a_notice_names_every_cause_and_is_absent_without_losses() {
        assert_eq!(
            report().notice().as_deref(),
            Some("Trajectory observer: 5 events lost (3 outbox full, 2 not acknowledged at exit).")
        );
        let complete = ObserverLossReport {
            overflow: 0,
            unacknowledged: 0,
            ..report()
        };
        assert_eq!(complete.notice(), None);
        assert_eq!(complete.to_string(), "0 events lost");
    }

    #[test]
    fn the_last_report_is_read_back() {
        let dir = std::env::temp_dir().join(format!("oms-next-losses-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(last_observer_losses(&dir), None);
        report().save(&dir).unwrap();
        assert_eq!(last_observer_losses(&dir), Some(report()));
        fs::remove_dir_all(&dir).unwrap();
    }
}
