//! The task that runs prompts, commands and changes of settings, one after the other. Commands
//! about other agents also run while a turn does.

use std::{collections::VecDeque, future::pending, pin::pin};

use oms_frontend_tui::WorkerRequest;
use tokio::sync::{mpsc, watch};

use super::{
    REQUEST_QUEUE, TuiWorkerState,
    actions::{ActionOutcome, describe_session_bound_action, handle_tui_action},
    commands::{handle_runtime_command, split_command},
    live_stack::teardown_live_stack,
    own_turns::NextTurn,
    prompt::handle_user_prompt,
    settings::{SettingChanges, apply_setting_changes, save_setting_changes, send_settings},
    side_commands::SideCommands,
    ui::Ui,
    wait_for_shutdown,
};

/// Requests that arrived while a turn was running.
type Waiting = VecDeque<WorkerRequest>;

/// What the worker does next.
enum Work {
    Request(WorkerRequest),
    /// Another agent has written to the main agent.
    OwnTurn,
    End,
}

/// Work on `requests` until the program ends. Returns what the user should know about the session
/// that was open.
pub(super) async fn run_worker(
    mut state: TuiWorkerState,
    mut requests: mpsc::Receiver<WorkerRequest>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Option<String> {
    let mut waiting = Waiting::new();
    loop {
        let work = tokio::select! {
            biased;
            () = wait_for_shutdown(&mut shutdown_rx) => Work::End,
            request = next_request(&mut waiting, &mut requests) => {
                request.map_or(Work::End, Work::Request)
            }
            () = main_agent_is_asked(&state) => Work::OwnTurn,
        };
        #[cfg(feature = "mesh")]
        if let (Work::Request(_), Some(live)) = (&work, &state.active) {
            if let Some(desk) = &live.desk {
                desk.user_is_here();
            }
        }
        let is_ending = match work {
            Work::Request(WorkerRequest::Prompt(prompt)) => {
                state.own_turns.user_is_here();
                if !prompt.trim().is_empty() {
                    state.last_user_prompt = Some(prompt.clone());
                }
                run_turn(
                    &mut state,
                    prompt,
                    &mut requests,
                    &mut waiting,
                    &mut shutdown_rx,
                )
                .await
            }
            Work::Request(WorkerRequest::Command(command)) => {
                match Box::pin(handle_runtime_command(
                    &mut state,
                    &command,
                    &mut shutdown_rx,
                ))
                .await
                {
                    ActionOutcome::Continue => {
                        if std::mem::take(&mut state.missed_session) {
                            take_back_requests(&state.ui, &mut waiting, &mut requests).await;
                        }
                        false
                    }
                    ActionOutcome::RunPrompt(prompt) => {
                        state.own_turns.user_is_here();
                        if !prompt.trim().is_empty() {
                            state.last_user_prompt = Some(prompt.clone());
                        }
                        run_turn(
                            &mut state,
                            prompt,
                            &mut requests,
                            &mut waiting,
                            &mut shutdown_rx,
                        )
                        .await
                    }
                    ActionOutcome::Ending => true,
                }
            }
            Work::Request(WorkerRequest::Action(action)) => {
                match Box::pin(handle_tui_action(&mut state, action, &mut shutdown_rx)).await {
                    ActionOutcome::Continue => {
                        if std::mem::take(&mut state.missed_session) {
                            take_back_requests(&state.ui, &mut waiting, &mut requests).await;
                        }
                        false
                    }
                    ActionOutcome::RunPrompt(prompt) => {
                        state.own_turns.user_is_here();
                        if !prompt.trim().is_empty() {
                            state.last_user_prompt = Some(prompt.clone());
                        }
                        run_turn(
                            &mut state,
                            prompt,
                            &mut requests,
                            &mut waiting,
                            &mut shutdown_rx,
                        )
                        .await
                    }
                    ActionOutcome::Ending => true,
                }
            }
            Work::Request(WorkerRequest::ChangeSetting { key, change }) => {
                let mut changes = SettingChanges::new(key, change);
                changes.add_waiting(&mut waiting, &mut requests);
                Box::pin(apply_setting_changes(&mut state, changes, &mut shutdown_rx)).await
            }
            Work::OwnTurn => match state.own_turns.next() {
                // The messages are the prompt.
                NextTurn::Now => {
                    run_turn(
                        &mut state,
                        String::new(),
                        &mut requests,
                        &mut waiting,
                        &mut shutdown_rx,
                    )
                    .await
                }
                NextTurn::Later(reason) => {
                    postpone_turn(&state).await;
                    if let Some(reason) = reason {
                        state.ui.info("SWARM", reason).await;
                    }
                    false
                }
            },
            Work::End => true,
        };
        if is_ending {
            break;
        }
        send_settings(&mut state).await;
    }

    // The interface has shown these as done.
    let mut unsaved = SettingChanges::default();
    for request in waiting
        .into_iter()
        .chain(std::iter::from_fn(|| requests.try_recv().ok()))
    {
        if let WorkerRequest::ChangeSetting { key, change } = request {
            unsaved.add(key, change);
        }
    }
    save_setting_changes(&mut state, unsaved).await;
    state.host_ui.dismiss_all();
    teardown_live_stack(state.active.take()).await
}

async fn next_request(
    waiting: &mut Waiting,
    requests: &mut mpsc::Receiver<WorkerRequest>,
) -> Option<WorkerRequest> {
    match waiting.pop_front() {
        Some(request) => Some(request),
        None => requests.recv().await,
    }
}

/// Drop what the user has sent for a session that did not open, and tell them what it was. Changes
/// of settings stay, because they hold for every session.
async fn take_back_requests(
    ui: &Ui,
    waiting: &mut Waiting,
    requests: &mut mpsc::Receiver<WorkerRequest>,
) {
    let mut kept = Waiting::new();
    let mut dropped = Vec::new();
    while let Some(request) = waiting.pop_front().or_else(|| requests.try_recv().ok()) {
        match request {
            WorkerRequest::Prompt(text) => dropped.push(text),
            WorkerRequest::Command(text) => {
                let (name, arg) = split_command(&text);
                // The interface waits for the list, but this chooses no session yet.
                let is_list = name == "/resume" && arg.is_empty();
                if matches!(name.as_str(), "/resume" | "/new" | "/fresh") {
                    kept.push_back(WorkerRequest::Command(text));
                    if !is_list {
                        // What comes after it is for the session that it opens.
                        break;
                    }
                } else {
                    dropped.push(text);
                }
            }
            change @ WorkerRequest::ChangeSetting { .. } => kept.push_back(change),
            WorkerRequest::Action(action) => {
                if let Some(description) = describe_session_bound_action(&action) {
                    dropped.push(description);
                } else {
                    kept.push_back(WorkerRequest::Action(action));
                }
            }
        }
    }
    kept.append(waiting);
    *waiting = kept;
    if !dropped.is_empty() {
        let text = format!(
            "What you sent next was not run, because the session or branch that it was for did not open. Send it again if it is for this one:\n\n{}",
            dropped.join("\n\n")
        );
        ui.warning("SESSION", text).await;
    }
}

/// Resolves when another agent has written to the main agent.
#[cfg(feature = "mesh")]
async fn main_agent_is_asked(state: &TuiWorkerState) {
    match state
        .active
        .as_ref()
        .and_then(|live| live.stack.swarm.as_ref())
    {
        Some(member) => member.is_asked().await,
        None => pending().await,
    }
}

#[cfg(not(feature = "mesh"))]
async fn main_agent_is_asked(_: &TuiWorkerState) {
    pending::<()>().await;
}

#[cfg_attr(
    not(feature = "mesh"),
    expect(
        clippy::unused_async,
        unused_variables,
        reason = "without a swarm nobody writes to the agent"
    )
)]
async fn postpone_turn(state: &TuiWorkerState) {
    #[cfg(feature = "mesh")]
    if let Some(member) = state
        .active
        .as_ref()
        .and_then(|live| live.stack.swarm.as_ref())
    {
        member.postpone().await;
    }
}

/// Run a turn, and beside it the commands that do not need the runtime. All other requests go to
/// `waiting`. Returns whether the program is ending.
async fn run_turn(
    state: &mut TuiWorkerState,
    prompt: String,
    requests: &mut mpsc::Receiver<WorkerRequest>,
    waiting: &mut Waiting,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    let commands = SideCommands::of(state);
    let mut is_ending_rx = shutdown_rx.clone();
    let (command_tx, mut command_rx) = mpsc::channel::<String>(REQUEST_QUEUE);
    let mut side_work = pin!(async {
        while let Some(command) = command_rx.recv().await {
            commands.run(&command).await;
        }
    });
    let is_ending = {
        let mut turn = pin!(handle_user_prompt(state, prompt, shutdown_rx));
        loop {
            tokio::select! {
                biased;
                is_ending = &mut turn => break is_ending,
                // It goes on for as long as there can be another command.
                () = &mut side_work => {}
                Some(request) = requests.recv(), if waiting.len() < REQUEST_QUEUE => {
                    if let Some(request) = start_beside(request, waiting, &command_tx) {
                        waiting.push_back(request);
                    }
                }
            }
        }
    };
    drop(command_tx);
    tokio::select! {
        biased;
        () = wait_for_shutdown(&mut is_ending_rx) => true,
        () = side_work => is_ending,
    }
}

/// Run a request beside the turn, or return it if it has to wait.
fn start_beside(
    request: WorkerRequest,
    waiting: &Waiting,
    commands: &mpsc::Sender<String>,
) -> Option<WorkerRequest> {
    // What waits can end the session that the command is meant for.
    let may_overtake = waiting
        .iter()
        .all(|request| matches!(request, WorkerRequest::Prompt(_)));
    match request {
        WorkerRequest::Command(command) if may_overtake && SideCommands::include(&command) => {
            commands
                .try_send(command)
                .err()
                .map(|error| WorkerRequest::Command(error.into_inner()))
        }
        request => Some(request),
    }
}
