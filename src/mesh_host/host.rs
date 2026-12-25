//! Starts subagents for the members of the swarm, and ends them with the session.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak},
    time::Duration,
};

use async_trait::async_trait;
use oms_mesh::{
    address::{MemberId, MemberRef},
    channels::{ChannelBus, MemberHandle, WorkerHost},
    error::MeshError,
    roster::MemberRecord,
};
use tokio::{sync::Mutex as AsyncMutex, task::JoinSet, time::timeout};

use super::{agent::Agent, inbox::Inbox, relayed_turns::RelayedTurns, subagent, swarm::Swarm};

/// Most subagents that run at the same time. Each one has a session with its own tools.
pub(crate) const MAX_SUBAGENTS: usize = 16;

/// The terminal UI and the board call the user so, so no subagent can have this name.
const NAME_OF_USER: &str = "you";

/// The number of the main agent.
const MAIN: u64 = 0;

/// An agent that runs here.
struct Berth {
    /// Names can be used again, numbers are not.
    number: u64,
    /// The number of the agent that has started it.
    starter: u64,
    agent: Arc<Agent>,
}

/// The agents of this process and the tasks that run them.
#[derive(Default)]
struct Crew {
    /// Without the main agent nobody can start a subagent.
    berths: BTreeMap<MemberId, Berth>,
    tasks: JoinSet<()>,
    last_number: u64,
}

impl Crew {
    fn main(&self) -> Result<&Berth, MeshError> {
        self.berths
            .get(&MemberId::main())
            .ok_or_else(|| MeshError::Busy("the session of this node".to_owned()))
    }

    /// The agent whose rights a new member gets a part of. For the user and for other nodes that is
    /// the main agent.
    fn starter(&self, record: &MemberRecord) -> Result<&Berth, MeshError> {
        let main = self.main()?;
        match &record.spawned_by {
            Some(starter)
                if starter.node == record.node_id && starter.member != MemberId::operator() =>
            {
                self.berths
                    .get(&starter.member)
                    .ok_or_else(|| MeshError::NotRunning(starter.member.to_string()))
            }
            _ => Ok(main),
        }
    }
}

/// Runs the subagents of this node.
#[derive(Default)]
pub(super) struct SubagentHost {
    swarm: OnceLock<Weak<Swarm>>,
    crew: Mutex<Crew>,
    relayed: Arc<RelayedTurns>,
    /// Held while a subagent gets its session, so that no two choose the same number for it.
    pub(super) opening: AsyncMutex<()>,
}

impl SubagentHost {
    pub(super) fn belong_to(&self, swarm: &Arc<Swarm>) {
        self.swarm.get_or_init(|| Arc::downgrade(swarm));
    }

    fn crew(&self) -> MutexGuard<'_, Crew> {
        self.crew.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The turns that the subagents of this node have started for each other.
    pub(super) fn relayed(&self) -> Arc<RelayedTurns> {
        Arc::clone(&self.relayed)
    }

    /// Whether `member` has to use another provider than its own one for `model`. Also true if
    /// nobody knows, because then the user should decide.
    pub(super) fn needs_other_provider(&self, member: &MemberId, model: &str) -> bool {
        let agent = self
            .crew()
            .berths
            .get(member)
            .map(|berth| Arc::clone(&berth.agent));
        agent.is_none_or(|agent| agent.needs_other_provider(model))
    }

    /// From now on members can start subagents, which get a part of what the main agent has.
    pub(super) fn open(&self, main: Agent) {
        let berth = Berth {
            number: MAIN,
            starter: MAIN,
            agent: Arc::new(main),
        };
        self.crew().berths.insert(MemberId::main(), berth);
    }

    /// End all subagents and wait until they have stopped. What takes longer than `limit` is
    /// dropped, which ends its tools.
    pub(super) async fn close(&self, bus: &ChannelBus, limit: Duration) {
        let (members, mut tasks) = {
            let mut crew = self.crew();
            // This also keeps new ones from starting.
            crew.berths.remove(&MemberId::main());
            let members: Vec<_> = crew.berths.keys().cloned().collect();
            (members, std::mem::take(&mut crew.tasks))
        };
        let ending = async {
            for member in members {
                end(bus, &member, "the session was closed").await;
            }
            while tasks.join_next().await.is_some() {}
        };
        if timeout(limit, ending).await.is_err() {
            tasks.shutdown().await;
        }
        self.crew().berths.clear();
    }

    pub(super) fn abort(&self) {
        self.crew().tasks.abort_all();
    }

    /// Forget an agent that has ended, and end those that it has started: they work for nobody.
    async fn leave(&self, bus: &ChannelBus, member: &MemberId, number: u64) {
        let orphans: Vec<_> = {
            let mut crew = self.crew();
            if crew
                .berths
                .get(member)
                .is_some_and(|berth| berth.number == number)
            {
                crew.berths.remove(member);
            }
            crew.berths
                .iter()
                .filter(|(_, berth)| berth.starter == number)
                .map(|(member, _)| member.clone())
                .collect()
        };
        for orphan in orphans {
            end(bus, &orphan, "whoever has started it has ended").await;
        }
    }
}

/// End a member in the name of the main agent. Nothing is wrong if it has already ended.
async fn end(bus: &ChannelBus, member: &MemberId, reason: &str) {
    let target = MemberRef::local(member.clone());
    let reason = reason.parse().unwrap_or_default();
    bus.kill(&MemberId::main(), &target, reason).await.ok();
}

#[async_trait]
impl WorkerHost for SubagentHost {
    async fn start(&self, worker: MemberHandle) -> Result<(), MeshError> {
        let record = worker.bus().member(worker.id())?;
        let name = record.member_id.as_str();
        if name.eq_ignore_ascii_case(NAME_OF_USER) {
            return Err(MeshError::Invalid {
                what: "member",
                reason: format!("a subagent cannot have the name `{name}`, which means the user"),
            });
        }
        let (starter, starter_agent) = {
            let crew = self.crew();
            let starter = crew.starter(&record)?;
            (starter.number, Arc::clone(&starter.agent))
        };
        let agent = Arc::new(starter_agent.subagent(&record)?);
        let (bus, member) = (worker.bus().clone(), worker.id().clone());
        let inbox = Arc::new(Inbox::new(bus.clone(), member.clone(), self.relayed())?);
        let swarm = self.swarm.get().cloned().unwrap_or_default();

        let mut crew = self.crew();
        // The session can have been closed in the meantime.
        crew.main()?;
        while crew.tasks.try_join_next().is_some() {}
        if crew.berths.len() > MAX_SUBAGENTS {
            return Err(MeshError::LimitReached {
                what: "subagents at the same time",
                limit: MAX_SUBAGENTS,
            });
        }
        let number = crew.last_number.saturating_add(1);
        crew.last_number = number;
        let berth = Berth {
            number,
            starter,
            agent: Arc::clone(&agent),
        };
        crew.berths.insert(record.member_id.clone(), berth);
        crew.tasks.spawn(async move {
            Box::pin(subagent::run(&swarm, worker, &agent, &record, &inbox)).await;
            if let Some(swarm) = swarm.upgrade() {
                swarm.host().leave(&bus, &member, number).await;
            }
        });
        Ok(())
    }
}
