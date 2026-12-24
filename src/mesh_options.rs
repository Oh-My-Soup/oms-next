//! Whether the swarm of a session reaches other machines, and how.
//!
//! # Security Invariants
//! - `#![forbid(unsafe_code)]`
//! - Without an address the swarm stays in this process and opens no port.
//! - Nothing here is secret. An invitation is read only from the environment variable
//!   [`INVITE_VARIABLE`], and is never written to the config.

#![forbid(unsafe_code)]

use crate::config::OmsNextConfig;

/// The environment variable with the invitation that a node needs when it joins a mesh for the
/// first time.
pub const INVITE_VARIABLE: &str = "OMS_MESH_INVITE";

/// What a program says about the mesh when it starts a session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MeshOptions {
    /// Whether the swarm may reach other machines at all. Only the terminal UI shows who is there,
    /// so everything else ignores the addresses.
    pub uses_network: bool,
    pub listen: Option<String>,
    pub control_plane: Option<String>,
    pub node_name: Option<String>,
}

/// How far a swarm reaches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MeshReach {
    /// It stays in this process.
    Process,
    /// Nodes on other machines can connect to this address.
    Listen(String),
    /// It belongs to the mesh that has its control plane at this address.
    Join(String),
}

/// The settings of the mesh that are in effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MeshSettings {
    pub(crate) reach: MeshReach,
    pub(crate) node_name: Option<String>,
}

impl MeshSettings {
    /// A node either has a mesh of its own or joins another one, so one address on the command
    /// line replaces both of the config. If the config has both, the node joins.
    pub(crate) fn new(cfg: &OmsNextConfig, opts: &MeshOptions) -> Self {
        let reach = reach(&opts.listen, &opts.control_plane)
            .or_else(|| reach(&cfg.mesh_listen, &cfg.mesh_control_plane))
            .filter(|_| opts.uses_network)
            .unwrap_or(MeshReach::Process);
        let node_name = [&opts.node_name, &cfg.mesh_node_name]
            .into_iter()
            .find_map(|name| filled(name.as_deref()));
        Self { reach, node_name }
    }

    /// Whether other machines take part.
    pub(crate) fn uses_network(&self) -> bool {
        self.reach != MeshReach::Process
    }
}

#[expect(
    clippy::ref_option,
    reason = "both callers have a pair of fields that belong together"
)]
fn reach(listen: &Option<String>, control_plane: &Option<String>) -> Option<MeshReach> {
    filled(control_plane.as_deref())
        .map(MeshReach::Join)
        .or_else(|| filled(listen.as_deref()).map(MeshReach::Listen))
}

fn filled(text: Option<&str>) -> Option<String> {
    text.map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_wins_over_the_config_and_nothing_means_no_port() {
        let some = |text: &str| Some(text.to_owned());
        let listening = OmsNextConfig {
            mesh_listen: some("0.0.0.0:7700"),
            mesh_node_name: some("desk"),
            ..OmsNextConfig::default()
        };
        let both = OmsNextConfig {
            mesh_control_plane: some("hub:7700"),
            ..listening.clone()
        };
        let options = |listen: &str, control_plane: &str| MeshOptions {
            uses_network: true,
            listen: some(listen),
            control_plane: some(control_plane),
            node_name: None,
        };
        let listen = |address: &str| MeshReach::Listen(address.to_owned());
        let join = |address: &str| MeshReach::Join(address.to_owned());
        for (cfg, opts, reach) in [
            (
                &OmsNextConfig::default(),
                options("", " "),
                MeshReach::Process,
            ),
            (&listening, options("", ""), listen("0.0.0.0:7700")),
            (
                &listening,
                options("127.0.0.1:1", ""),
                listen("127.0.0.1:1"),
            ),
            (&listening, options("", "hub:1"), join("hub:1")),
            (&both, options("", ""), join("hub:7700")),
            (&both, options("127.0.0.1:1", ""), listen("127.0.0.1:1")),
        ] {
            let settings = MeshSettings::new(cfg, &opts);
            assert_eq!(settings.reach, reach, "{opts:?}");
            let elsewhere = MeshOptions {
                uses_network: false,
                ..opts
            };
            let settings = MeshSettings::new(cfg, &elsewhere);
            assert_eq!(settings.reach, MeshReach::Process);
        }

        let named = MeshOptions {
            node_name: some("lap"),
            ..MeshOptions::default()
        };
        assert_eq!(MeshSettings::new(&listening, &named).node_name, some("lap"));
        let unnamed = MeshSettings::new(&listening, &MeshOptions::default());
        assert_eq!(unnamed.node_name, some("desk"));
    }
}
