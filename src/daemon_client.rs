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
    DaemonAutoSpawnBuilder, DaemonClient, DaemonError, LeaseHolder, SessionLeaseRecord,
    default_daemon_socket_path, default_daemon_state_db_path,
};
use tokio::{sync::oneshot, task::JoinHandle, time::sleep};

use crate::config::OmsResult;

/// Default idle auto-exit timeout for auto-spawned coordination daemons (15 minutes).
const DEFAULT_DAEMON_IDLE_TIMEOUT: Duration = Duration::from_mins(15);

/// How long the lease of a session lasts. It is renewed three times in this time.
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

/// Lease of a session at the daemon. It is renewed until it is released or dropped.
#[derive(Debug)]
pub(crate) struct DaemonSessionLease {
    /// Nothing is sent here. The keeper releases the lease when this is gone.
    open: oneshot::Sender<()>,
    keeper: JoinHandle<()>,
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
        match claim_or_take_over(&mut client, session_id, &holder).await {
            Ok(record) => Ok(Some(Self::keep(
                socket_path,
                session_id,
                holder,
                record.lease_epoch,
                DEFAULT_SESSION_LEASE_TTL_MS,
            ))),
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

    /// Renew the claimed lease from now on.
    fn keep(
        socket_path: PathBuf,
        session_id: SessionId,
        holder: LeaseHolder,
        lease_epoch: LeaseEpoch,
        ttl_ms: u64,
    ) -> Self {
        let (open, closed) = oneshot::channel();
        let lease = HeldLease {
            socket_path,
            session_id,
            holder,
            lease_epoch,
            ttl_ms,
        };
        Self {
            open,
            keeper: tokio::spawn(lease.renew_until(closed)),
        }
    }

    /// Release the session lease on clean session teardown.
    pub(crate) async fn release(self) {
        drop(self.open);
        #[expect(
            clippy::let_underscore_must_use,
            reason = "teardown lease release is best-effort; daemon TTL expires stale leases"
        )]
        let _ = self.keeper.await;
    }
}

/// Claim the lease of `session_id`. A frontend starts the new runtime of a session before it closes
/// the old one, so a lease that this program already holds is taken over.
async fn claim_or_take_over(
    client: &mut DaemonClient,
    session_id: SessionId,
    holder: &LeaseHolder,
) -> Result<SessionLeaseRecord, DaemonError> {
    let claimed = client
        .claim_lease(session_id, holder.clone(), DEFAULT_SESSION_LEASE_TTL_MS)
        .await;
    let Err(DaemonError::LeaseConflict(conflict)) = claimed else {
        return claimed;
    };

    let is_own = client
        .inspect_lease(session_id)
        .await?
        .and_then(|record| record.holder)
        .is_some_and(|current| current.pid == holder.pid);
    if !is_own {
        return Err(DaemonError::LeaseConflict(conflict));
    }
    client
        .takeover_lease(
            session_id,
            holder.clone(),
            DEFAULT_SESSION_LEASE_TTL_MS,
            "the same program restarts the runtime of the session",
        )
        .await
}

/// What the keeper of a lease knows about it.
struct HeldLease {
    socket_path: PathBuf,
    session_id: SessionId,
    holder: LeaseHolder,
    lease_epoch: LeaseEpoch,
    ttl_ms: u64,
}

impl HeldLease {
    /// Renew the lease until the sender of `closed` is gone, then release it.
    async fn renew_until(mut self, mut closed: oneshot::Receiver<()>) {
        let interval = Duration::from_millis(self.ttl_ms / 3);
        loop {
            let renewal = async {
                sleep(interval).await;
                self.renew().await
            };
            tokio::select! {
                biased;
                _ = &mut closed => break,
                // The next round tries again. A daemon that restarts is back by then.
                renewed = renewal => if let Ok(lease_epoch) = renewed {
                    self.lease_epoch = lease_epoch;
                }
            }
        }

        if let Ok(mut client) = DaemonClient::connect(&self.socket_path).await {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "best-effort; daemon TTL expires stale leases"
            )]
            let _ = client
                .release_lease(self.session_id, self.holder.engine_id, self.lease_epoch)
                .await;
        }
    }

    /// Extend the lease. If it is gone, because the computer slept or the daemon was restarted,
    /// claim it again, which fails if somebody else has it now.
    async fn renew(&self) -> Result<LeaseEpoch, DaemonError> {
        let mut client = DaemonClient::connect(&self.socket_path).await?;
        let extended = client
            .heartbeat_lease(
                self.session_id,
                self.holder.engine_id,
                self.lease_epoch,
                self.ttl_ms,
            )
            .await;
        let record = match extended {
            Ok(record) => record,
            Err(_) => {
                client
                    .claim_lease(self.session_id, self.holder.clone(), self.ttl_ms)
                    .await?
            }
        };
        Ok(record.lease_epoch)
    }
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use oms_daemon::{DaemonServer, DaemonServerHandle, DaemonServices};

    use super::*;

    const SESSION: SessionId = SessionId::new(7);

    fn start_daemon(name: &str) -> (PathBuf, DaemonServerHandle) {
        let dir = std::env::temp_dir().join(format!("oms-lease-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let daemon = DaemonServer::bind(dir.join("d.sock"), DaemonServices::new()).unwrap();
        (dir, daemon.spawn())
    }

    /// The holder of the lease, if it has not run out.
    async fn current_holder(client: &mut DaemonClient) -> Option<EngineId> {
        let (record, now) = client
            .inspect_lease_with_server_time(SESSION)
            .await
            .unwrap();
        let record = record.filter(|record| record.expires_at_unix_ms > now.unwrap())?;
        record.holder.map(|holder| holder.engine_id)
    }

    #[tokio::test]
    async fn a_lease_outlives_its_ttl_while_the_session_is_open() {
        const TTL_MS: u64 = 900;
        let (dir, daemon) = start_daemon("renew");
        let mut client = DaemonClient::connect(daemon.socket_path()).await.unwrap();
        let holder = LeaseHolder {
            engine_id: EngineId::new(1),
            pid: std::process::id(),
            started_at_unix_ms: now_unix_ms(),
        };
        let record = client
            .claim_lease(SESSION, holder.clone(), TTL_MS)
            .await
            .unwrap();
        let lease = DaemonSessionLease::keep(
            daemon.socket_path().to_path_buf(),
            SESSION,
            holder,
            record.lease_epoch,
            TTL_MS,
        );

        sleep(Duration::from_millis(TTL_MS * 2)).await;
        assert_eq!(current_holder(&mut client).await, Some(EngineId::new(1)));
        lease.release().await;
        assert_eq!(current_holder(&mut client).await, None);

        drop(client);
        daemon.shutdown().await;
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_new_runtime_of_the_same_program_takes_the_lease_over() {
        let (dir, daemon) = start_daemon("replace");
        let mut client = DaemonClient::connect(daemon.socket_path()).await.unwrap();
        let claim = async |engine: u64| {
            let socket = Some(daemon.socket_path());
            DaemonSessionLease::try_claim(socket, SESSION, EngineId::new(engine), false)
                .await
                .unwrap()
                .unwrap()
        };
        let old = claim(1).await;
        let new = claim(2).await;
        old.release().await;
        assert_eq!(current_holder(&mut client).await, Some(EngineId::new(2)));
        new.release().await;
        assert_eq!(current_holder(&mut client).await, None);

        drop(client);
        daemon.shutdown().await;
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
