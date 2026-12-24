//! A running swarm, and who keeps it while the runtime of a session changes.

#[cfg(feature = "frontend-tui")]
use std::{
    collections::BTreeSet,
    sync::{MutexGuard, PoisonError},
};
use std::{path::Path, sync::Arc, time::Duration};

use oms_contracts::SessionId;
#[cfg(feature = "frontend-tui")]
use oms_mesh::address::ChannelName;
use oms_mesh::{
    address::MemberId,
    channels::{ChannelBus, WorkerHost},
    node::MeshNode,
    report::{Report, Severity},
};
use oms_security_runtime::StreamingLiteralRedactor;
use tokio::sync::{Mutex, broadcast};

use super::{
    host::SubagentHost,
    inbox::Inbox,
    network::{Invitation, Mesh},
};
use crate::{
    config::OmsResult,
    mesh_options::{MeshReach, MeshSettings},
};

/// Problems that can wait for somebody who shows them.
const MAX_PROBLEMS: usize = 32;
/// How long the port of a mesh can take to close.
const CLOSING_TIME: Duration = Duration::from_millis(200);

/// The members of this node with their channels, in this process or as a part of a larger mesh.
pub(crate) struct Swarm {
    mesh: Mesh,
    host: Arc<SubagentHost>,
    /// What the main agent has not read yet. It stays here while the runtime changes.
    inbox: Arc<Inbox>,
    settings: MeshSettings,
    invitation: Invitation,
    problems: broadcast::Sender<String>,
    /// Channels that the user does not want to see.
    #[cfg(feature = "frontend-tui")]
    hidden: std::sync::Mutex<BTreeSet<ChannelName>>,
}

impl Swarm {
    async fn start(
        settings: MeshSettings,
        invitation: Invitation,
        data_dir: &Path,
    ) -> OmsResult<Arc<Self>> {
        let host = Arc::new(SubagentHost::default());
        let problems = broadcast::Sender::new(MAX_PROBLEMS);
        let listener = problems.clone();
        let report = Report::new(move |severity, text| {
            if severity == Severity::Problem {
                // Nobody has to listen.
                listener.send(text).ok();
            }
        });
        let runs_workers = Arc::clone(&host) as Arc<dyn WorkerHost>;
        let mesh = Mesh::start(&settings, &invitation, data_dir, runs_workers, report).await?;
        let inbox = Inbox::new(mesh.bus().clone(), MemberId::main(), host.relayed())
            .map_err(|error| error.to_string())?;
        let swarm = Arc::new(Self {
            mesh,
            host,
            inbox: Arc::new(inbox),
            settings,
            invitation,
            problems,
            #[cfg(feature = "frontend-tui")]
            hidden: std::sync::Mutex::default(),
        });
        swarm.host.belong_to(&swarm);
        Ok(swarm)
    }

    pub(crate) fn node(&self) -> &MeshNode {
        self.mesh.node()
    }

    pub(crate) fn bus(&self) -> &ChannelBus {
        self.mesh.bus()
    }

    /// Tell the user about a problem, or the main agent if nobody shows it to the user.
    pub(super) fn report_problem(&self, text: String) {
        if let Err(broadcast::error::SendError(text)) = self.problems.send(text) {
            self.inbox.note(text);
        }
    }

    pub(super) fn host(&self) -> &SubagentHost {
        &self.host
    }

    pub(super) fn inbox(&self) -> &Arc<Inbox> {
        &self.inbox
    }

    /// Keep the invitation to the mesh out of a session.
    pub(super) fn protect_secrets(&self, redactor: &StreamingLiteralRedactor) -> OmsResult<()> {
        self.invitation.protect(redactor)
    }
}

/// What the user sees of the swarm.
#[cfg(feature = "frontend-tui")]
impl Swarm {
    /// The addresses at which other machines can connect. Empty if no port is open.
    pub(crate) fn addresses(&self) -> Vec<String> {
        self.mesh.addresses()
    }

    /// How far the swarm reaches. It can be less than the settings ask for.
    pub(crate) fn reach(&self) -> &MeshReach {
        &self.settings.reach
    }

    /// What the connection to other machines cannot do at the moment.
    pub(crate) fn problems(&self) -> broadcast::Receiver<String> {
        self.problems.subscribe()
    }

    /// Let the main agent know something that nobody has written to it.
    pub(crate) fn tell_main(&self, text: String) {
        self.inbox.note(text);
    }

    fn hidden(&self) -> MutexGuard<'_, BTreeSet<ChannelName>> {
        self.hidden.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn hide(&self, channel: &ChannelName) {
        self.hidden().insert(channel.clone());
    }

    pub(crate) fn show(&self, channel: &ChannelName) {
        self.hidden().remove(channel);
    }

    pub(crate) fn is_hidden(&self, channel: &ChannelName) -> bool {
        self.hidden().contains(channel)
    }
}

impl Drop for Swarm {
    /// A subagent holds on to the channels, and they to it.
    fn drop(&mut self) {
        self.host.abort();
    }
}

/// The swarm of the session that is open, and the settings that it was started for.
struct Kept {
    session_id: SessionId,
    wanted: MeshSettings,
    swarm: Arc<Swarm>,
}

/// Keeps the swarm of a program. The runtime of a session is replaced whenever the user changes the
/// model or a setting, and the channels should survive that.
#[derive(Default)]
pub(crate) struct MeshKeeper {
    invitation: Invitation,
    kept: Mutex<Option<Kept>>,
}

impl MeshKeeper {
    /// A keeper for a program that can join a mesh.
    #[cfg(feature = "frontend-tui")]
    pub(crate) fn from_environment() -> Self {
        Self {
            invitation: Invitation::from_environment(),
            kept: Mutex::default(),
        }
    }

    /// Whether `text` has the code in it that marks the messages of the open session.
    #[cfg(feature = "frontend-tui")]
    pub(crate) async fn has_code_in(&self, text: &str) -> bool {
        let kept = self.kept.lock().await;
        kept.as_ref()
            .is_some_and(|kept| text.contains(&kept.swarm.inbox.code()))
    }

    /// The swarm for a session: the one that runs, or else a new one. If other machines cannot be
    /// reached, it stays in this process. `notices` gets what the user should know.
    pub(crate) async fn swarm_for(
        &self,
        session_id: SessionId,
        wanted: MeshSettings,
        data_dir: &Path,
        notices: &mut Vec<String>,
    ) -> Option<Arc<Swarm>> {
        let mut kept = self.kept.lock().await;
        if let Some(kept) = kept.as_mut().filter(|kept| kept.wanted == wanted) {
            if kept.session_id == session_id {
                return Some(Arc::clone(&kept.swarm));
            }
            // Others are connected to it, so it goes on with the next session.
            if kept.swarm.settings.uses_network() && kept.swarm.inbox.clear().is_ok() {
                kept.session_id = session_id;
                return Some(Arc::clone(&kept.swarm));
            }
        }
        // The port and the folder have to be free for the next one.
        let had_port = kept
            .take()
            .is_some_and(|kept| kept.swarm.settings.uses_network());
        let start =
            |settings: MeshSettings| Swarm::start(settings, self.invitation.clone(), data_dir);
        let mut started = start(wanted.clone()).await;
        if had_port && started.is_err() {
            tokio::time::sleep(CLOSING_TIME).await;
            started = start(wanted.clone()).await;
        }
        if let (Err(problem), true) = (&started, wanted.uses_network()) {
            notices.push(match &wanted.reach {
                MeshReach::Join(address) => format!(
                    "This node did not join the mesh at `{address}`: {problem}. The swarm stays in this process until the next start."
                ),
                MeshReach::Listen(address) => format!(
                    "Other machines cannot join at `{address}`: {problem}. The swarm stays in this process until the next start."
                ),
                MeshReach::Process => problem.clone(),
            });
            let local = MeshSettings {
                reach: MeshReach::Process,
                node_name: None,
            };
            started = start(local).await;
        }
        match started {
            Ok(swarm) => {
                *kept = Some(Kept {
                    session_id,
                    wanted,
                    swarm: Arc::clone(&swarm),
                });
                Some(swarm)
            }
            Err(problem) => {
                notices.push(format!(
                    "The agent has no subagents, because its swarm did not start: {problem}."
                ));
                None
            }
        }
    }
}

#[cfg(feature = "frontend-tui")]
#[cfg(test)]
mod tests {
    use std::fs;

    use oms_mesh::{channels::MemberSpec, command::MeshCommand};

    use super::*;

    const SOON: Duration = Duration::from_secs(20);

    /// The swarm of a new program, and what it says to the user.
    async fn swarm(
        invitation: &str,
        reach: MeshReach,
        data_dir: &Path,
    ) -> (Arc<Swarm>, Vec<String>) {
        let keeper = MeshKeeper {
            invitation: Invitation::new(invitation),
            kept: Mutex::default(),
        };
        let settings = MeshSettings {
            reach,
            node_name: None,
        };
        let mut notices = Vec::new();
        let swarm = keeper
            .swarm_for(SessionId::new(1), settings, data_dir, &mut notices)
            .await;
        (swarm.unwrap(), notices)
    }

    #[tokio::test]
    async fn another_machine_needs_an_invitation_once_and_stays_alone_without_it() {
        let dir = std::env::temp_dir().join(format!("oms-next-join-{}", std::process::id()));
        let (home, laptop) = (dir.join("home"), dir.join("laptop"));
        for data_dir in [&home, &laptop] {
            fs::create_dir_all(data_dir).unwrap();
        }
        let anywhere = MeshReach::Listen("127.0.0.1:0".to_owned());
        let (desk, notices) = swarm("", anywhere, &home).await;
        assert!(notices.is_empty(), "{notices:?}");
        let at_desk = MeshReach::Join(desk.addresses().pop().unwrap());

        let (alone, notices) = swarm("", at_desk.clone(), &laptop).await;
        assert_eq!(alone.reach(), &MeshReach::Process);
        assert!(notices[0].contains("`OMS_MESH_INVITE`"), "{notices:?}");
        drop(alone);

        let user = desk.bus().register(MemberSpec::operator()).unwrap();
        let command = MeshCommand::parse("token invite --name laptop").unwrap();
        let created = desk.node().execute(&MemberId::operator(), command).await;
        let text = created.unwrap().text;
        // As it stands in a narrow terminal.
        let (start, end) = text.lines().last().unwrap().trim().split_at(90);
        let invitation = format!("{start}\n    {end}");
        for invitation in [&invitation, ""] {
            let (joined, notices) = swarm(invitation, at_desk.clone(), &laptop).await;
            assert!(notices.is_empty(), "{notices:?}");
            assert_eq!(joined.reach(), &at_desk);
            joined.node().connected(SOON).await.unwrap();
            drop(joined);
        }
        drop(user);
        drop(desk);
        // Windows refuses deleting files until background mesh tasks release their handles.
        let mut last_error = None;
        for _ in 0..40 {
            match fs::remove_dir_all(&dir) {
                Ok(()) => {
                    last_error = None;
                    break;
                }
                Err(error) => {
                    last_error = Some(error);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
        assert!(
            last_error.is_none(),
            "failed removing `{}`: {last_error:?}",
            dir.display()
        );
    }

    #[tokio::test]
    async fn the_main_agent_learns_of_problems_that_nobody_shows_to_the_user() {
        let (swarm, _) = swarm("", MeshReach::Process, Path::new("unused")).await;
        let mut shown = swarm.problems();
        swarm.report_problem("first".to_owned());
        assert_eq!(shown.recv().await, Ok("first".to_owned()));
        assert!(swarm.inbox().next_batch().is_empty());
        drop(shown);
        swarm.report_problem("second".to_owned());
        assert!(swarm.inbox().next_batch().text().contains("second"));
    }
}
