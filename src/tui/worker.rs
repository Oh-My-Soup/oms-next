//! The task that runs prompts, commands and changes of settings, one after the other.

use oms_frontend_tui::WorkerRequest;
use tokio::sync::{mpsc, watch};

use super::{
    TuiWorkerState,
    commands::handle_runtime_command,
    live_stack::teardown_live_stack,
    prompt::handle_user_prompt,
    settings::{SettingChanges, apply_setting_changes, save_setting_changes, send_settings},
    wait_for_shutdown,
};

/// Work on `requests` until the program ends. Returns what the user should know about the session
/// that was open.
pub(super) async fn run_worker(
    mut state: TuiWorkerState,
    mut requests: mpsc::Receiver<WorkerRequest>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Option<String> {
    let mut waiting = None;
    loop {
        let request = tokio::select! {
            biased;
            () = wait_for_shutdown(&mut shutdown_rx) => break,
            request = next_request(&mut waiting, &mut requests) => request,
        };
        let is_ending = match request {
            Some(WorkerRequest::Prompt(prompt)) => {
                handle_user_prompt(&mut state, prompt, &mut shutdown_rx).await
            }
            Some(WorkerRequest::Command(command)) => {
                Box::pin(handle_runtime_command(
                    &mut state,
                    &command,
                    &mut shutdown_rx,
                ))
                .await
            }
            Some(WorkerRequest::ChangeSetting { key, change }) => {
                let mut changes = SettingChanges::new(key, change);
                waiting = changes.add_waiting(&mut requests);
                Box::pin(apply_setting_changes(&mut state, changes, &mut shutdown_rx)).await
            }
            None => true,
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
    teardown_live_stack(state.active.take()).await
}

async fn next_request(
    waiting: &mut Option<WorkerRequest>,
    requests: &mut mpsc::Receiver<WorkerRequest>,
) -> Option<WorkerRequest> {
    match waiting.take() {
        Some(request) => Some(request),
        None => requests.recv().await,
    }
}
