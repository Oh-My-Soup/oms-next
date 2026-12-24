//! The life of a subagent: a session of its own, and a turn for everything that it is asked.

use std::sync::{Arc, Weak};

use oms_mesh::{
    address::{MemberId, Recipient},
    channels::{MemberEvent, MemberHandle, OutgoingMessage, TurnOutcome},
    roster::MemberRecord,
};
use oms_runtime::RuntimeError;
use oms_sdk::CancelSignal;

use super::{
    agent::Agent,
    briefing::Duties,
    inbox::Inbox,
    link::SwarmLink,
    relayed_turns::{MAX_RELAYED_TURNS, Permit},
    swarm::Swarm,
    turn::{is_overdue, outcome, run_turn},
};
use crate::{
    config::OmsResult,
    runtime_stack::{
        ActiveRuntimeStack, ShutdownReport, StackRole, SubagentSession, build_runtime_stack,
    },
    session_resume::SUBAGENT_TITLE,
    tools::has_tool_pack,
};

const AFTER_TURN: &str =
    "Your answer goes back at the end of your turn, so `wait` for the results that it needs.";

/// Run a subagent until somebody ends it.
pub(super) async fn run(
    swarm: &Weak<Swarm>,
    member: MemberHandle,
    agent: &Agent,
    record: &MemberRecord,
    inbox: &Arc<Inbox>,
) {
    let Some(task) = next_task(swarm, &member, inbox).await else {
        return;
    };
    let opened = tokio::select! {
        biased;
        _ = member.killed() => Err("somebody ended it before it began".to_owned()),
        opened = open_session(swarm, &member, agent, record, inbox, &task) => opened,
    };
    match opened {
        Ok(stack) => work(swarm, &member, inbox, stack).await,
        Err(problem) => {
            let outcome = TurnOutcome::Failed(format!("the subagent did not start: {problem}"));
            member.finish_turn(outcome).await;
        }
    }
}

/// Wait for the next turn, and return the text that starts it. `None` once somebody has ended the
/// member.
///
/// A turn that subagents may no longer start fails at once. What it brings waits in the inbox.
async fn next_task(swarm: &Weak<Swarm>, member: &MemberHandle, inbox: &Inbox) -> Option<String> {
    loop {
        let event = member.next_event().await?;
        let (permit, task) = (inbox.permit(&event), task_text(&event));
        let instructor = match &event {
            MemberEvent::Steer(note) => Some(note.from.clone()),
            MemberEvent::Wake(_) => None,
        };
        inbox.take_in(event);
        if permit == Permit::Granted {
            return Some(task);
        }
        if permit == Permit::JustUsedUp {
            let problem = format!(
                "The subagents have started {MAX_RELAYED_TURNS} turns for each other, so they get no more until you or the main agent write to one of them. `{}` was the first one that had to stop.",
                member.id()
            );
            report(swarm, [problem]);
        }
        let reason = "subagents have started too many turns for each other, and wait for a message of `main` or `operator`";
        // Whoever asks gets the failure of the turn, but an instruction is no question.
        if let Some(from) = instructor {
            let text = format!("Your instruction waits, because {reason}.");
            if let Ok(text) = text.parse() {
                let message = OutgoingMessage::new(Recipient::Member(from.into()), text);
                // Somebody who has ended does not need it.
                member.send(message).await.ok();
            }
        }
        member
            .finish_turn(TurnOutcome::Failed(reason.to_owned()))
            .await;
    }
}

/// Tell the user about problems. Without a swarm nobody is there to read them.
fn report(swarm: &Weak<Swarm>, problems: impl IntoIterator<Item = String>) {
    if let Some(swarm) = swarm.upgrade() {
        for problem in problems {
            swarm.report_problem(problem);
        }
    }
}

/// End the session of the subagent `name`, and tell the user what went wrong.
async fn end_session(swarm: &Weak<Swarm>, name: &MemberId, mut stack: ActiveRuntimeStack) {
    let mut ending = ShutdownReport::default();
    stack.shut_down(&mut ending).await;
    let notices = ending.notices().into_iter();
    report(
        swarm,
        notices.map(|text| format!("Subagent {name}: {text}")),
    );
}

/// What a subagent has to do, to find out what agents already know about it.
fn task_text(event: &MemberEvent) -> String {
    match event {
        MemberEvent::Wake(turn) => turn
            .messages
            .last()
            .map_or_default(|message| message.body.as_str().to_owned()),
        MemberEvent::Steer(note) => note.note.as_str().to_owned(),
    }
}

/// Give the subagent a session of its own in the same database, with the model and the tools of
/// `agent`.
async fn open_session(
    swarm: &Weak<Swarm>,
    member: &MemberHandle,
    agent: &Agent,
    record: &MemberRecord,
    inbox: &Arc<Inbox>,
    task: &str,
) -> OmsResult<ActiveRuntimeStack> {
    let running = swarm.upgrade().ok_or("the swarm has ended")?;
    let (bus, name) = (member.bus(), member.id());
    let pack = agent.tool_pack();
    let duties = Duties {
        name: name.to_string(),
        role: record.role.to_string(),
        starter: record.spawned_by.as_ref().map_or_else(
            || MemberId::main().to_string(),
            |starter| bus.display(starter),
        ),
        can_talk: has_tool_pack(&pack, "mesh"),
        can_start_subagents: agent.can_start_subagents(record),
        has_board: agent.has_board(),
        mail_code: inbox.code(),
    };
    let session = SubagentSession {
        authority: agent.authority,
        instructions: with_memory(&running, agent, name, task, duties.instructions()).await,
        link: SwarmLink::new(
            &running,
            inbox,
            name,
            AFTER_TURN,
            agent.opts.approves_unseen(&agent.cfg),
        ),
        is_guest: agent.guest_of.is_some(),
        #[cfg(feature = "tool-board")]
        board_identity: board_identity(agent, name)?,
    };

    let _opening = running.host().opening.lock().await;
    let mut stack = Box::pin(build_runtime_stack(
        &agent.cfg,
        &agent.opts,
        Arc::new(agent.named_approvals(bus, name)),
        None,
        None,
        StackRole::Subagent(&session),
    ))
    .await?;
    let role = if record.role.is_empty() {
        String::new()
    } else {
        format!(": {}", record.role)
    };
    // The lists of sessions leave out what has such a title.
    let title = format!("{SUBAGENT_TITLE}{name}{role}");
    if let Err(error) = stack.coordinator.set_title(&title).await {
        end_session(swarm, name, stack).await;
        return Err(format!("its session did not get a title: {error}"));
    }
    let news = stack
        .skipped_notices
        .iter()
        .filter(|notice| !agent.known_notices.contains(notice))
        .map(|notice| format!("Subagent {name}: {notice}"));
    report(swarm, news);
    Ok(stack)
}

/// `instructions` with what the board knows about the task. A guest does not get to see it.
#[cfg(feature = "tool-board")]
async fn with_memory(
    swarm: &Swarm,
    agent: &Agent,
    name: &MemberId,
    task: &str,
    mut instructions: String,
) -> String {
    use super::shared_memory::recall;
    use crate::config::resolve_workspace_policy;

    if agent.guest_of.is_some() || !agent.has_board() {
        return instructions;
    }
    let opts = &agent.opts;
    let recalled = async {
        let (_, is_exposed) =
            resolve_workspace_policy(&opts.workspace, &opts.data_dir, opts.explicit_data_dir)?;
        let workspace = is_exposed.then(|| opts.workspace.clone());
        recall(&opts.data_dir, workspace, task).await
    };
    match recalled.await {
        Ok(memory) if memory.is_empty() => {}
        Ok(memory) => {
            instructions.push_str("\n\n");
            instructions.push_str(&memory);
        }
        Err(problem) => {
            swarm.report_problem(format!(
                "{name} starts without the shared memory: {problem}"
            ));
        }
    }
    instructions
}

#[cfg(not(feature = "tool-board"))]
#[expect(
    clippy::unused_async,
    reason = "without a board there is nothing to wait for"
)]
async fn with_memory(_: &Swarm, _: &Agent, _: &MemberId, _: &str, instructions: String) -> String {
    instructions
}

/// Who the subagent is on the board. Another subagent, or one with the same name in another
/// session, is somebody else, so they can vote on the posts of each other.
#[cfg(feature = "tool-board")]
fn board_identity(
    agent: &Agent,
    name: &MemberId,
) -> OmsResult<Option<crate::tools::BoardIdentity>> {
    if !has_tool_pack(&agent.tool_pack(), "board") {
        return Ok(None);
    }
    let node = agent.guest_of.map_or_default(|node| node.to_hex());
    crate::tools::BoardIdentity::derive(
        &agent.opts.data_dir,
        name.as_str(),
        &[
            "oms-next subagent",
            &agent.opts.workspace.to_string_lossy(),
            &agent.main_session.to_string(),
            &node,
            name.as_str(),
        ],
    )
    .map(Some)
    .map_err(|error| format!("it has no name on the board: {error}"))
}

/// Take turns until somebody ends the member.
async fn work(
    swarm: &Weak<Swarm>,
    member: &MemberHandle,
    inbox: &Inbox,
    mut stack: ActiveRuntimeStack,
) {
    loop {
        let result = tokio::select! {
            biased;
            result = run_turn(
                member,
                inbox,
                &mut stack.coordinator,
                String::new(),
                CancelSignal::never(),
            ) => result,
            () = is_overdue(member) => Err(RuntimeError::Cancelled),
        };
        let outcome = outcome(&result, &stack.redactor, inbox);
        member.finish_turn(outcome).await;
        if next_task(swarm, member, inbox).await.is_none() {
            break;
        }
    }
    end_session(swarm, member.id(), stack).await;
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use oms_mesh::{
        caps::MeshCap,
        channels::{MemberSpec, WaitRequest},
        one::{MeshOne, MeshOneConfig},
        text::Label,
    };

    use super::*;
    use crate::mesh_host::relayed_turns::RelayedTurns;

    #[tokio::test]
    async fn whoever_instructs_a_subagent_beyond_the_limit_hears_that_it_waits() {
        let mesh = MeshOne::start(MeshOneConfig::in_memory()).await.unwrap();
        let bus = mesh.bus();
        let names: [MemberId; 2] = ["Lead", "Scout"].map(|name| name.parse().unwrap());
        let [lead_name, scout_name] = &names;
        let main = bus.register(MemberSpec::main()).unwrap();
        let lead = bus
            .register(MemberSpec {
                capabilities: MeshCap::ALL,
                ..MemberSpec::worker(lead_name.clone(), Label::default())
            })
            .unwrap();
        let scout = bus
            .register(MemberSpec {
                spawned_by: Some(lead.address().clone()),
                ..MemberSpec::worker(scout_name.clone(), Label::default())
            })
            .unwrap();
        let relayed = Arc::new(RelayedTurns::default());
        while relayed.request() == Permit::Granted {}
        let inbox = Inbox::new(bus.clone(), scout_name.clone(), relayed).unwrap();

        let ended = Weak::new();
        let instruct = async {
            let scout = "Scout".parse().unwrap();
            let note = "look again".parse().unwrap();
            bus.steer(lead_name, &scout, note).await.unwrap();
            let limit = Duration::from_secs(20);
            let answer = lead.wait(WaitRequest::for_anyone(limit)).await.unwrap();
            let text = answer.unwrap().body.as_str().to_owned();
            assert!(text.contains("Your instruction waits"), "{text}");
            let go_on = OutgoingMessage::new("Scout".parse().unwrap(), "go on".parse().unwrap());
            main.send(go_on).await.unwrap();
        };
        let (task, ()) = tokio::join!(next_task(&ended, &scout, &inbox), instruct);
        assert_eq!(task.as_deref(), Some("go on"));
        assert!(inbox.next_batch().text().contains("look again"));
    }

    #[cfg(feature = "provider-ollama")]
    #[tokio::test]
    async fn remote_guest_subagents_do_not_auto_load_active_local_store_modules() {
        use std::{collections::BTreeSet, fs};

        use oms_contracts::{
            ArtifactDigest, ContentDigest, ModuleId, ModuleIdentity, ModuleTransport, PublisherId,
            RelativeResourcePath, StoreTrustRootId, TrustClass,
        };
        use oms_mesh::{address::MemberAddress, identity::MeshIdentity, roster::MemberState};
        use oms_runtime::DenyAllApprovalChannel;
        use oms_store::{
            ActiveModulePointer, HostGrantStore, StoreManager, current_target_triple,
            project_context_scope,
        };
        use semver::Version;

        use crate::{
            config::{ObserverChoice, OmsNextConfig, ToolPackPreset},
            mesh_host::{authority, swarm::MeshKeeper},
            mesh_options::{MeshOptions, MeshSettings},
            providers::Routing,
            runtime_stack::{RuntimeLaunchOptions, workspace_handle},
            tools::build_authority_layers,
        };

        let dir = std::env::temp_dir().join(format!("oms-next-guest-store-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let workspace = dir.join("workspace");
        let data_dir = dir.join("data");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&data_dir).unwrap();

        // Register an authorized active confined store module for the workspace scope.
        let module_id = "test/guest-blocked";
        let grant_store = HostGrantStore::open_for_data_dir(&data_dir).unwrap();
        let canonical_ws = oms_platform_user::canonicalize(&workspace).unwrap();
        let context = project_context_scope(&canonical_ws);
        let policy_epoch = grant_store.current_policy_epoch().unwrap();
        let identity = ModuleIdentity {
            store_trust_root_id: StoreTrustRootId::new("local-root").unwrap(),
            module_id: ModuleId::new(module_id).unwrap(),
            publisher_id: PublisherId::new("oms-dev").unwrap(),
            version: Version::new(0, 1, 0),
            target_triple: current_target_triple(),
            transport: ModuleTransport::NativeRpcStdio,
            artifact_digest: ArtifactDigest::sha256_of(b"guest-blocked-artifact"),
        };
        grant_store
            .grant(&identity, &context, Vec::new(), policy_epoch, None)
            .unwrap();
        let store_mgr = StoreManager::new(data_dir.clone(), grant_store);
        let pointer = ActiveModulePointer {
            identity,
            trust_class: TrustClass::ConfinedNative,
            entrypoint_rel_path: RelativeResourcePath::parse("bin/guest-blocked").unwrap(),
            manifest_sha256: ContentDigest::sha256_of(b"guest-blocked-manifest"),
            requested_capabilities: Vec::new(),
            discovered_tools: Vec::new(),
            policy_epoch,
            activated_at_unix_secs: 1_750_000_000,
        };
        let pointer_path = store_mgr.active_pointer_path(module_id, &context);
        fs::create_dir_all(pointer_path.parent().unwrap()).unwrap();
        fs::write(&pointer_path, serde_json::to_vec(&pointer).unwrap()).unwrap();
        let profile = store_mgr.show_profile(&context).unwrap();
        assert_eq!(profile.active_modules.len(), 1);
        assert!(profile.active_modules[0].grant_check.is_authorized());

        let keeper = MeshKeeper::default();
        let mut notices = Vec::new();
        let swarm = keeper
            .swarm_for(
                oms_contracts::SessionId::new(1),
                MeshSettings::new(&OmsNextConfig::default(), &MeshOptions::default()),
                &data_dir,
                &mut notices,
            )
            .await
            .unwrap();
        let bus = swarm.bus();
        let local_node = bus.node();
        let remote_node = MeshIdentity::generate().unwrap().node_id();

        let ws_handle = workspace_handle().unwrap();
        let pack = ToolPackPreset::parse("files,mesh");
        let mut main_authority = build_authority_layers(&ws_handle, &pack, true);
        authority::may_delegate(&mut main_authority);
        let main_agent = Agent {
            cfg: OmsNextConfig::default(),
            opts: RuntimeLaunchOptions {
                workspace: workspace.clone(),
                data_dir: data_dir.clone(),
                explicit_data_dir: true,
                session_id: None,
                branch_id: None,
                require_existing_session: false,
                provider_override: Some("ollama".to_owned()),
                model_override: Some("test-model".to_owned()),
                endpoint_override: Some("http://127.0.0.1:1".to_owned()),
                thinking_effort_override: None,
                routing: Routing::default(),
                tools_override: Some(pack),
                memory_override: Some(crate::config::MemoryBackendChoice::Off),
                observer_override: Some(ObserverChoice::Off),
                mode_override: None,
                goal_override: None,
                auto_approve: false,
                approval_mode_override: None,
                explicit_store_modules: Vec::new(),
                oms_agent_dir: None,
                mesh: MeshOptions::default(),
            },
            authority: main_authority,
            approvals: Arc::new(DenyAllApprovalChannel::default()),
            #[cfg(feature = "tool-board")]
            main_session: 1,
            depth: 0,
            guest_of: None,
            known_notices: Vec::new(),
        };

        let open_for = async |name: &str, starter_node| {
            let member_id: MemberId = name.parse().unwrap();
            let member = bus
                .register(MemberSpec::worker(member_id.clone(), Label::default()))
                .unwrap();
            let record = MemberRecord {
                member_id: member_id.clone(),
                node_id: local_node,
                role: Label::default(),
                model: None,
                state: MemberState::Idle,
                channels: BTreeSet::new(),
                capabilities: MeshCap::worker(),
                waiting_for: None,
                spawned_by: Some(MemberAddress::new(starter_node, MemberId::main())),
                updated_at_ms: 0,
            };
            let sub = main_agent.subagent(&record).unwrap();
            let inbox = Arc::new(Inbox::new(bus.clone(), member_id, Arc::default()).unwrap());
            let mut stack = open_session(
                &Arc::downgrade(&swarm),
                &member,
                &sub,
                &record,
                &inbox,
                "inspect workspace",
            )
            .await
            .unwrap();
            let skipped = stack.skipped_notices.clone();
            let mut report = ShutdownReport::default();
            stack.shut_down(&mut report).await;
            drop(stack);
            skipped
        };

        // Positive control (CS-53): a local subagent attempts to auto-load the active module.
        let local_notices = open_for("LocalScout", local_node).await;
        assert!(
            local_notices
                .iter()
                .any(|notice| notice.contains(module_id)),
            "expected local subagent to attempt auto-loading active store module, got {local_notices:?}"
        );

        // Remote guest subagent must NOT load or attempt to load any local store module.
        let guest_notices = open_for("GuestScout", remote_node).await;
        assert!(
            !guest_notices
                .iter()
                .any(|notice| notice.contains(module_id)),
            "remote guest subagent must skip all local store modules, got {guest_notices:?}"
        );

        drop(swarm);
        drop(keeper);
        drop(store_mgr);
        fs::remove_dir_all(&dir).unwrap();
    }
}
