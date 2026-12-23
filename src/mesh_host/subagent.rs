//! The life of a subagent: a session of its own, and a turn for everything that it is asked.

use std::sync::{Arc, Weak};

use oms_mesh::{
    address::MemberId,
    channels::{MemberEvent, MemberHandle, TurnOutcome},
    roster::MemberRecord,
};
use oms_runtime::RuntimeError;
use oms_sdk::CancelSignal;

use super::{
    agent::Agent,
    briefing::Duties,
    inbox::Inbox,
    link::SwarmLink,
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
) {
    let inbox = Arc::new(Inbox::new(member.bus().clone(), member.id().clone()));
    // The first event brings the task.
    let Some(event) = member.next_event().await else {
        return;
    };
    let task = task_text(&event);
    inbox.take_in(event);
    let opened = tokio::select! {
        biased;
        _ = member.killed() => Err("somebody ended it before it began".to_owned()),
        opened = open_session(swarm, &member, agent, record, &inbox, &task) => opened,
    };
    match opened {
        Ok(stack) => work(&member, &inbox, stack).await,
        Err(problem) => {
            let outcome = TurnOutcome::Failed(format!("the subagent did not start: {problem}"));
            member.finish_turn(outcome).await;
        }
    }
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
        has_board: has_tool_pack(&pack, "board") && agent.authority.effective().flags.fs_write,
    };
    let session = SubagentSession {
        authority: agent.authority,
        instructions: with_memory(&running, agent, name, task, duties.instructions()).await,
        link: SwarmLink::new(&running, inbox, name, AFTER_TURN),
        #[cfg(feature = "tool-board")]
        board_identity: board_identity(agent, name),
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
        stack.shut_down(&mut ShutdownReport::default()).await;
        return Err(format!("its session did not get a title: {error}"));
    }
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

    if agent.guest_of.is_some() {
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
fn board_identity(agent: &Agent, name: &MemberId) -> crate::tools::BoardIdentity {
    let node = agent.guest_of.map_or_default(|node| node.to_hex());
    crate::tools::BoardIdentity::derive(
        name.as_str(),
        &[
            "oms-next subagent",
            &agent.opts.workspace.to_string_lossy(),
            &agent.main_session.to_string(),
            &node,
            name.as_str(),
        ],
    )
}

/// Take turns until somebody ends the member.
async fn work(member: &MemberHandle, inbox: &Inbox, mut stack: ActiveRuntimeStack) {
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
        member.finish_turn(outcome(&result, &stack.redactor)).await;
        match member.next_event().await {
            Some(event) => inbox.take_in(event),
            None => break,
        }
    }
    // Nobody is there to read what goes wrong now.
    stack.shut_down(&mut ShutdownReport::default()).await;
}
