//! What becomes of a message that waits for a turn, and of a turn that runs again.

use std::{
    fs,
    io::{self, Read as _},
    net::TcpStream,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc as blocking,
    },
    time::Duration,
};

use oms_contracts::{BranchId, ContentBlock, EngineEvent, MessageRole, SessionId};
use oms_frontend_tui::{InteractiveRuntimeUpdate, QueuedMessageOutcome, TuiAction, WorkerRequest};
use oms_sdk::SessionStore as _;
use oms_storage_sqlite::SqliteSessionStore;
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
    time::timeout,
};

use super::run_worker;
use crate::tui::test_worker::{
    ANSWER, TestWorker,
    ollama_server::{send_message, serve},
};

/// Longest time for anything that should happen soon.
const SOON: Duration = Duration::from_secs(20);

/// A worker with this model, before its runtime starts.
fn worker(
    label: &str,
    model: impl Fn(&mut TcpStream, Value) -> io::Result<()> + Clone + Send + 'static,
) -> TestWorker {
    let mut worker = TestWorker::new(label);
    worker.state.opts.endpoint_override = Some(serve(model));
    worker
}

fn answer(stream: &mut TcpStream) -> io::Result<()> {
    send_message(stream, &json!({ "role": "assistant", "content": ANSWER }))
}

fn last_message(request: &Value) -> &str {
    let messages = request["messages"].as_array().unwrap();
    messages.last().unwrap()["content"].as_str().unwrap()
}

/// A worker that does what is sent to it, and what it has told the interface.
struct Program {
    dir: PathBuf,
    requests: mpsc::Sender<WorkerRequest>,
    updates: mpsc::Receiver<InteractiveRuntimeUpdate>,
    seen: Vec<InteractiveRuntimeUpdate>,
    task: JoinHandle<Option<String>>,
    _shutdown: watch::Sender<bool>,
}

impl Program {
    async fn start(mut worker: TestWorker) -> Self {
        worker.start().await;
        let (requests, received) = mpsc::channel(32);
        let (shutdown, shutdown_rx) = watch::channel(false);
        let (dir, state, updates) = worker.into_parts();
        Self {
            dir,
            requests,
            updates,
            seen: Vec::new(),
            task: tokio::spawn(run_worker(state, received, shutdown_rx)),
            _shutdown: shutdown,
        }
    }

    async fn send(&self, action: TuiAction) {
        let request = WorkerRequest::Action(action);
        self.requests.send(request).await.unwrap();
    }

    async fn prompt(&self, prompt: &str) {
        let request = WorkerRequest::Prompt(prompt.to_owned());
        self.requests.send(request).await.unwrap();
    }

    /// Wait for the next update of this kind, and return what `find` takes from it.
    async fn next<T>(
        &mut self,
        what: &str,
        find: impl Fn(&InteractiveRuntimeUpdate) -> Option<T>,
    ) -> T {
        let waiting = async {
            loop {
                let update = self.updates.recv().await.unwrap();
                let found = find(&update);
                self.seen.push(update);
                if let Some(found) = found {
                    return found;
                }
            }
        };
        let found = timeout(SOON, waiting).await.ok();
        found.unwrap_or_else(|| panic!("no {what}: {:?}", self.seen))
    }

    async fn turn_end(&mut self) -> EngineEvent {
        self.next("end of a turn", |update| match update {
            InteractiveRuntimeUpdate::Engine(
                event @ (EngineEvent::TurnCompleted { .. } | EngineEvent::TurnFailed { .. }),
            ) => Some(event.clone()),
            _ => None,
        })
        .await
    }

    /// Let the worker do what was sent to it. Returns the prompts that the session has then, and
    /// everything that the interface got.
    async fn finish(mut self) -> (Vec<String>, Vec<InteractiveRuntimeUpdate>) {
        drop(self.requests);
        timeout(SOON, self.task).await.unwrap().unwrap();
        while let Ok(update) = self.updates.try_recv() {
            self.seen.push(update);
        }

        let store = SqliteSessionStore::open(self.dir.join("data/sessions.sqlite")).unwrap();
        let transcript = store
            .load_transcript(SessionId::new(1), BranchId::initial())
            .await
            .unwrap();
        let prompts = transcript
            .iter()
            .filter(|message| message.role == MessageRole::User)
            .map(|message| match &message.content[..] {
                [ContentBlock::Text { text }] => text.clone(),
                content => panic!("{content:?}"),
            })
            .collect();
        drop(store);
        fs::remove_dir_all(&self.dir).unwrap();
        (prompts, self.seen)
    }
}

fn left(update: &InteractiveRuntimeUpdate) -> Option<(u64, QueuedMessageOutcome)> {
    match update {
        InteractiveRuntimeUpdate::QueuedMessageLeft { id, outcome } => Some((*id, outcome.clone())),
        _ => None,
    }
}

#[tokio::test]
async fn a_queued_message_runs_once_or_comes_back() {
    let (release, held) = blocking::channel::<()>();
    let held = Arc::new(Mutex::new(held));
    let worker = worker("steering", move |stream, request| {
        if last_message(&request) == "first question" {
            held.lock().unwrap().recv().ok();
        }
        answer(stream)
    });
    let mut program = Box::pin(Program::start(worker)).await;
    program.prompt("first question").await;
    let steering = |id, text: &str| TuiAction::SubmitSteering {
        id,
        text: text.to_owned(),
    };
    let follow_up = TuiAction::EnqueueFollowUp {
        id: 2,
        text: "a mistake".to_owned(),
    };
    program.send(steering(1, "steer")).await;
    program.send(follow_up).await;
    program.send(steering(3, "last question")).await;
    // It comes back while the turn still runs.
    program.send(TuiAction::DequeueToComposer { id: 2 }).await;
    let returned = QueuedMessageOutcome::Returned {
        text: "a mistake".to_owned(),
    };
    assert_eq!(program.next("answer", left).await, (2, returned.clone()));

    release.send(()).unwrap();
    let started = |text: &str| QueuedMessageOutcome::Started {
        text: text.to_owned(),
    };
    assert_eq!(program.next("start", left).await, (1, started("steer")));
    // Too late, because the model has it already.
    program.send(TuiAction::DequeueToComposer { id: 1 }).await;

    let (prompts, updates) = program.finish().await;
    assert_eq!(prompts, ["first question", "steer", "last question"]);
    let all: Vec<_> = updates.iter().filter_map(left).collect();
    let expected = [
        (2, returned),
        (1, started("steer")),
        (3, started("last question")),
    ];
    assert_eq!(all, expected);
}

#[tokio::test]
async fn a_retried_turn_stops_when_the_user_cancels_it() {
    let asked = Arc::new(AtomicUsize::new(0));
    let (waits_tx, mut waits) = mpsc::unbounded_channel();
    let mut worker = worker("retry-cancel", move |stream, _| {
        if asked.fetch_add(1, Ordering::SeqCst) != 1 {
            return answer(stream);
        }
        waits_tx.send(()).unwrap();
        // The retry gets no answer. Both an end and an error mean that nobody waits for one.
        while matches!(stream.read(&mut [0; 64]), Ok(count) if count > 0) {}
        Ok(())
    });
    let (cancel_tx, cancel_rx) = watch::channel(None);
    worker.state.turn_cancel_rx = cancel_rx;
    let mut program = Box::pin(Program::start(worker)).await;
    program.prompt("question").await;
    program.turn_end().await;

    program.send(TuiAction::RetryLastTurn).await;
    let run_id = program
        .next("start of the retry", |update| match update {
            InteractiveRuntimeUpdate::Engine(EngineEvent::TurnStarted { run_id, .. }) => {
                Some(*run_id)
            }
            _ => None,
        })
        .await;
    timeout(SOON, waits.recv()).await.unwrap().unwrap();
    cancel_tx.send_replace(Some(run_id));
    let end = program.turn_end().await;
    assert!(
        matches!(&end, EngineEvent::TurnFailed { code, .. } if code == "CANCELLED"),
        "{end:?}"
    );

    // A cancelled turn can run again too.
    program.send(TuiAction::RetryLastTurn).await;
    let end = program.turn_end().await;
    assert!(matches!(end, EngineEvent::TurnCompleted { .. }), "{end:?}");
    program.finish().await;
}

/// The runtime does not repeat what a tool has done, but the user still gets another try.
#[cfg(feature = "tool-edit")]
#[tokio::test]
async fn a_retry_that_the_runtime_refuses_is_a_new_turn_with_the_same_prompt() {
    let asked = Arc::new(AtomicUsize::new(0));
    let mut worker = worker("retry-refused", move |stream, _| {
        if asked.fetch_add(1, Ordering::SeqCst) != 0 {
            return answer(stream);
        }
        let arguments = json!({ "patch": "[notes.txt#0000]\nCUT 1.=1\n" });
        let call = json!({ "function": { "name": "edit", "arguments": arguments } });
        let message = json!({ "role": "assistant", "content": "", "tool_calls": [call] });
        send_message(stream, &message)
    });
    worker.state.opts.tools_override = Some(crate::config::ToolPackPreset::parse("edit"));
    let mut program = Box::pin(Program::start(worker)).await;
    program.prompt("question").await;
    program.turn_end().await;

    program.send(TuiAction::RetryLastTurn).await;
    let end = program.turn_end().await;
    assert!(matches!(end, EngineEvent::TurnCompleted { .. }), "{end:?}");
    let (prompts, updates) = program.finish().await;
    assert_eq!(prompts, ["question", "question"]);
    let retried = crate::tui::test_worker::notices(updates);
    assert!(
        retried
            .iter()
            .any(|notice| notice.code == "RETRY" && notice.message.contains("new turn")),
        "{retried:?}"
    );
}
