//! Live `oms-daemon` client wiring, detached auto-spawn, and per-session lease coordination.
//!
//! # Security Invariants
//! - `#![forbid(unsafe_code)]`
//! - Uses `oms_daemon::default_daemon_socket_path()` (`0o600` private Unix socket) unless an
//!   explicit socket path is configured.
//! - Explicit `--daemon-socket` fails closed on connection failure; implicit auto-connect is
//!   strictly best-effort so offline/isolated environments continue functioning cleanly.

#![forbid(unsafe_code)]

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use oms_contracts::{EngineId, LeaseEpoch, SessionId};
use oms_daemon::{
    DaemonAutoSpawnBuilder, DaemonClient, LeaseHolder, default_daemon_socket_path,
    default_daemon_state_db_path,
};

use crate::config::OmsResult;

/// Default idle auto-exit timeout for auto-spawned coordination daemons (15 minutes).
const DEFAULT_DAEMON_IDLE_TIMEOUT: Duration = Duration::from_mins(15);

/// Default lease TTL claimed for active runtime sessions (5 minutes, renewed on activity).
const DEFAULT_SESSION_LEASE_TTL_MS: u64 = 300_000;

/// Resolve the daemon socket path from an explicit CLI override or the default per-user socket.
pub fn resolve_daemon_socket(explicit: Option<&Path>) -> OmsResult<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    default_daemon_socket_path().map_err(|error| format!("failed resolving daemon socket: {error}"))
}

/// Resolve the default private SQLite state DB path for `oms-daemon`.
pub fn resolve_daemon_state_db(explicit: Option<&Path>) -> OmsResult<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    default_daemon_state_db_path()
        .map_err(|error| format!("failed resolving daemon state DB path: {error}"))
}

/// Connect to an already-running coordination daemon or detached auto-spawn one via the current
/// `oms-next` executable (`oms-next daemon serve ...`).
pub async fn connect_or_auto_spawn(
    socket: Option<&Path>,
    state_db: Option<&Path>,
) -> OmsResult<DaemonClient> {
    let socket_path = resolve_daemon_socket(socket)?;
    if let Ok(client) = DaemonClient::connect(&socket_path).await {
        return Ok(client);
    }

    let executable = std::env::current_exe()
        .map_err(|error| format!("failed resolving current oms-next executable: {error}"))?;
    let mut builder = DaemonAutoSpawnBuilder::new(executable, &socket_path)
        .with_args(["daemon", "serve"])
        .with_idle_timeout(DEFAULT_DAEMON_IDLE_TIMEOUT);
    if let Ok(db_path) = resolve_daemon_state_db(state_db) {
        builder = builder.with_state_db_path(db_path);
    }
    builder
        .ensure_running()
        .await
        .map_err(|error| format!("failed connecting or auto-spawning oms-daemon: {error}"))
}

/// Active daemon-coordinated session lease held for the lifetime of an `ActiveRuntimeStack`.
#[derive(Debug)]
pub(crate) struct DaemonSessionLease {
    socket_path: PathBuf,
    session_id: SessionId,
    engine_id: EngineId,
    lease_epoch: LeaseEpoch,
}

impl DaemonSessionLease {
    /// Attempt to claim a coordination lease for `session_id` on an already-running daemon
    /// (or auto-spawn when `auto_spawn` is true).
    pub(crate) async fn try_claim(
        socket: Option<&Path>,
        session_id: SessionId,
        engine_id: EngineId,
        auto_spawn: bool,
    ) -> Result<Option<Self>, String> {
        let socket_path = match resolve_daemon_socket(socket) {
            Ok(path) => path,
            Err(error) => {
                return if socket.is_some() {
                    Err(error)
                } else {
                    Ok(None)
                };
            }
        };

        let mut client = match DaemonClient::connect(&socket_path).await {
            Ok(client) => client,
            Err(_) if auto_spawn => match connect_or_auto_spawn(Some(&socket_path), None).await {
                Ok(client) => client,
                Err(error) => {
                    return if socket.is_some() {
                        Err(error)
                    } else {
                        Ok(None)
                    };
                }
            },
            Err(error) => {
                return if socket.is_some() {
                    Err(format!(
                        "failed connecting to daemon socket `{}`: {error}",
                        socket_path.display()
                    ))
                } else {
                    Ok(None)
                };
            }
        };

        let holder = LeaseHolder {
            engine_id,
            pid: std::process::id(),
            started_at_unix_ms: now_unix_ms(),
        };
        match client
            .claim_lease(session_id, holder, DEFAULT_SESSION_LEASE_TTL_MS)
            .await
        {
            Ok(record) => Ok(Some(Self {
                socket_path,
                session_id,
                engine_id,
                lease_epoch: record.lease_epoch,
            })),
            Err(error) => {
                if socket.is_some() {
                    Err(format!(
                        "daemon refused session lease for session {}: {error}",
                        session_id.as_u64()
                    ))
                } else {
                    Ok(None)
                }
            }
        }
    }

    /// Release the session lease on clean session teardown.
    pub(crate) async fn release(self) {
        if let Ok(mut client) = DaemonClient::connect(&self.socket_path).await {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "teardown lease release is best-effort; daemon TTL expires stale leases"
            )]
            let _ = client
                .release_lease(self.session_id, self.engine_id, self.lease_epoch)
                .await;
        }
    }
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}
