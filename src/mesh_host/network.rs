//! Starts the mesh that a swarm runs in: only in this process, also for other machines, or as a
//! part of a mesh that runs elsewhere.

use std::{fmt, path::Path, sync::Arc, time::Duration};

use oms_mesh::{
    access::MeshAccess,
    channels::{ChannelBus, WorkerHost},
    error::MeshError,
    invite::Invite,
    joined::{JoinConfig, JoinedMesh},
    node::MeshNode,
    one::{MeshOne, MeshOneConfig},
    report::Report,
};
use oms_security_runtime::{MIN_REDACTED_KEY_BYTES, ProtectedSecret, StreamingLiteralRedactor};

use crate::{
    config::OmsResult,
    mesh_options::{INVITE_VARIABLE, MeshReach, MeshSettings},
};

/// Longest wait for the control plane of another machine.
const START_LIMIT: Duration = Duration::from_secs(15);

/// The invitation with which this program can join a mesh for the first time. Whoever has it can
/// join in its place, so nothing shows or stores it.
///
/// Somebody who copies one from a terminal can get line breaks in it, so it is kept in parts.
#[derive(Clone, Default)]
pub(super) struct Invitation(Vec<String>);

impl fmt::Debug for Invitation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.is_empty() {
            "Invitation(None)"
        } else {
            "Invitation([hidden])"
        })
    }
}

#[cfg(feature = "frontend-tui")]
impl Invitation {
    /// Longer texts are no invitations.
    const MAX_BYTES: usize = 1024;

    pub(super) fn new(text: &str) -> Self {
        let is_possible = text.len() <= Self::MAX_BYTES;
        let parts = text.split_whitespace().filter(|_| is_possible);
        Self(parts.map(str::to_owned).collect())
    }

    pub(super) fn from_environment() -> Self {
        std::env::var(INVITE_VARIABLE).map_or_default(|text| Self::new(&text))
    }
}

impl Invitation {
    /// The errors do not quote it.
    fn parse(&self) -> Result<Option<Invite>, MeshError> {
        if self.0.is_empty() {
            return Ok(None);
        }
        self.0.concat().parse().map(Some)
    }

    /// Keep it out of everything that a session stores, shows or sends. A shell command could read
    /// it from the environment of this process.
    pub(super) fn protect(&self, redactor: &StreamingLiteralRedactor) -> OmsResult<()> {
        // A short part says nothing, but could stand in any other text.
        let parts = self
            .0
            .iter()
            .filter(|part| part.len() >= MIN_REDACTED_KEY_BYTES);
        for part in parts {
            let secret =
                ProtectedSecret::new(INVITE_VARIABLE, part.as_bytes(), b"[REDACTED]".as_slice());
            redactor
                .protect(secret)
                .map_err(|error| format!("`{INVITE_VARIABLE}` cannot be kept secret: {error}"))?;
        }
        Ok(())
    }
}

/// A mesh with this process as one of its nodes. The node leaves when this value is dropped.
#[derive(Debug)]
pub(super) enum Mesh {
    /// Its control plane runs here.
    Own(MeshOne),
    /// Its control plane runs elsewhere.
    Joined(JoinedMesh),
}

impl Mesh {
    /// Start the mesh of `settings`. `host` runs the subagents that members start on this node.
    pub(super) async fn start(
        settings: &MeshSettings,
        invitation: &Invitation,
        data_dir: &Path,
        host: Arc<dyn WorkerHost>,
        report: Report,
    ) -> OmsResult<Self> {
        let starting = async {
            let name = settings.node_name.as_deref().map(str::parse).transpose()?;
            // Without a data directory and an address it opens no file and no port.
            let own = MeshOneConfig {
                name: name.clone(),
                host: Some(Arc::clone(&host)),
                report: report.clone(),
                ..MeshOneConfig::in_memory()
            };
            match &settings.reach {
                MeshReach::Process => MeshOne::start(own).await.map(Self::Own),
                MeshReach::Listen(address) => {
                    let config = MeshOneConfig {
                        data_dir: Some(data_dir.join("mesh").join("one")),
                        listen: vec![address.parse()?],
                        ..own
                    };
                    MeshOne::start(config).await.map(Self::Own)
                }
                MeshReach::Join(address) => {
                    let access = MeshAccess {
                        data_dir: Some(data_dir.join("mesh").join("node")),
                        control_plane: Some(address.parse()?),
                        control_plane_id: None,
                        invite: invitation.parse()?,
                        name,
                    };
                    let config = JoinConfig {
                        host: Some(host),
                        report,
                        ..JoinConfig::new(access)
                    };
                    JoinedMesh::start(config).await.map(Self::Joined)
                }
            }
        };
        match tokio::time::timeout(START_LIMIT, starting).await {
            Ok(started) => started.map_err(|error: MeshError| match error {
                // It has an address, so only the invitation can be missing.
                MeshError::Invalid { what: "access", .. } => format!(
                    "the first time, it needs an invitation in the environment variable `{INVITE_VARIABLE}`"
                ),
                error => error.to_string(),
            }),
            Err(_) => Err("it took too long".to_owned()),
        }
    }

    pub(super) fn node(&self) -> &MeshNode {
        match self {
            Self::Own(mesh) => mesh.node(),
            Self::Joined(mesh) => mesh.node(),
        }
    }

    pub(super) fn bus(&self) -> &ChannelBus {
        self.node().bus()
    }

    /// The addresses at which other machines can connect, with the ports that the system chose.
    #[cfg(feature = "frontend-tui")]
    pub(super) fn addresses(&self) -> Vec<String> {
        let endpoints = match self {
            Self::Own(mesh) => mesh.endpoints(),
            Self::Joined(_) => &[],
        };
        endpoints
            .iter()
            .filter(|endpoint| matches!(endpoint, oms_mesh::transport::Endpoint::Tcp(_)))
            .map(ToString::to_string)
            .collect()
    }
}

#[cfg(feature = "frontend-tui")]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_stack::scrub_with_redactor;

    #[test]
    fn nothing_shows_a_part_of_an_invitation() {
        let invitation = Invitation::new(" omsmesh-invite1-0123\n    456789abcdef\n");
        assert_eq!(format!("{invitation:?}"), "Invitation([hidden])");
        let redactor = StreamingLiteralRedactor::with_default_limit(Vec::new()).unwrap();
        invitation.protect(&redactor).unwrap();
        for text in [
            "OMS_MESH_INVITE=omsmesh-invite1-0123\n    456789abcdef",
            "OMS_MESH_INVITE=omsmesh-invite1-0123456789abcdef",
        ] {
            let shown = scrub_with_redactor(&redactor, text);
            assert!(shown.starts_with("OMS_MESH_INVITE=[REDACTED]"), "{shown}");
            for part in ["omsmesh", "0123", "abcdef"] {
                assert!(!shown.contains(part), "{part}: {shown}");
            }
        }
    }
}
