//! What the user sees of the swarm and does in it, with a worker that runs as in the program.

#[path = "../../../tests/support/scripted_model.rs"]
mod scripted_model;

use std::{
    fs,
    future::pending,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use oms_contracts::{ApprovalDecision, ApprovalRequest, EngineEvent};
use oms_frontend_tui::{
    InteractiveRuntimeUpdate, NoticeLevel, SettingChange, SettingKey, WorkerRequest,
};
use oms_mesh::{
    access::MeshAccess,
    address::{MemberId, MemberRef},
    channels::{MemberEvent, MemberHandle, MemberSpec, SpawnRequest, WorkerHost},
    error::MeshError,
    joined::{JoinConfig, JoinedMesh},
};
use oms_runtime::{AutoApproveTrustedChannel, DenyAllApprovalChannel};
use oms_sdk::{SdkError, TrustedApprovalChannel};
use serde_json::json;
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
    time::timeout,
};

use self::scripted_model::{Reply, ScriptedModel};
use super::MAX_ERRANDS;
use crate::{
    config::{OmsNextConfig, ToolPackPreset},
    mesh_options::MeshOptions,
    tui::{
        test_worker::{ANSWER, SeenNotice, TestWorker, notices, ollama_server},
        worker::run_worker,
    },
};

/// Longest time for anything that should happen soon.
const SOON: Duration = Duration::from_secs(20);

/// A worker with this model, before its runtime starts.
fn worker(label: &str, model: &ScriptedModel, tools: &str) -> TestWorker {
    let mut worker = TestWorker::new(label);
    for opts in [&mut worker.state.opts, &mut worker.state.launch.opts] {
        opts.endpoint_override = Some(model.address.clone());
        opts.tools_override = Some(ToolPackPreset::parse(tools));
    }
    worker
}

/// The same worker with a mesh that other machines can join. It is the node `desk`.
fn networked(mut worker: TestWorker) -> TestWorker {
    worker.state.opts.mesh = MeshOptions {
        uses_network: true,
        listen: Some("127.0.0.1:0".to_owned()),
        node_name: Some("desk".to_owned()),
        ..MeshOptions::default()
    };
    worker
}

/// Start the runtime of a [`networked`] worker, and return the address of its mesh.
async fn start_networked(worker: &mut TestWorker) -> String {
    worker.start().await;
    let security = worker.answer("/security", NoticeLevel::Info).await;
    let (_, rest) = security.split_once("can join at ").unwrap();
    rest.split_whitespace().next().unwrap().to_owned()
}

/// Another machine with the name `laptop` that has joined the mesh of `program`.
async fn join_laptop(
    program: &mut Program,
    address: &str,
    host: Option<Arc<dyn WorkerHost>>,
) -> JoinedMesh {
    program
        .command("/swarm token invite --name laptop --caps discover,send-a2a,spawn-worker")
        .await;
    let invitation = program.notice("This invitation works once").await;
    assert_eq!(invitation.level, NoticeLevel::Success);
    let invitation = invitation.message.lines().last().unwrap().trim();
    let access = MeshAccess {
        data_dir: None,
        control_plane: Some(address.parse().unwrap()),
        control_plane_id: None,
        invite: Some(invitation.parse().unwrap()),
        name: None,
    };
    let laptop = JoinedMesh::start(JoinConfig {
        host,
        ..JoinConfig::new(access)
    })
    .await
    .unwrap();
    laptop.node().connected(SOON).await.unwrap();
    laptop
}

/// A worker that does what is sent to it, and what it has told the interface.
struct Program {
    dir: PathBuf,
    requests: mpsc::Sender<WorkerRequest>,
    updates: mpsc::Receiver<InteractiveRuntimeUpdate>,
    shutdown: watch::Sender<bool>,
    task: JoinHandle<Option<String>>,
    seen: Vec<InteractiveRuntimeUpdate>,
}

impl Program {
    async fn start(mut worker: TestWorker) -> Self {
        worker.start().await;
        Self::of(worker)
    }

    /// The program with a worker whose runtime runs already.
    fn of(worker: TestWorker) -> Self {
        let (requests, received) = mpsc::channel(32);
        let (shutdown, shutdown_rx) = watch::channel(false);
        let (dir, state, updates) = worker.into_parts();
        let task = tokio::spawn(run_worker(state, received, shutdown_rx));
        Self {
            dir,
            requests,
            updates,
            shutdown,
            task,
            seen: Vec::new(),
        }
    }

    async fn prompt(&self, prompt: &str) {
        let request = WorkerRequest::Prompt(prompt.to_owned());
        self.requests.send(request).await.unwrap();
    }

    async fn command(&self, command: &str) {
        let request = WorkerRequest::Command(command.to_owned());
        self.requests.send(request).await.unwrap();
    }

    /// Wait for an update that nobody has waited for yet.
    async fn update(
        &mut self,
        what: &str,
        is_it: impl Fn(&InteractiveRuntimeUpdate) -> bool,
    ) -> InteractiveRuntimeUpdate {
        let seen = self.seen.iter().position(&is_it);
        if let Some(index) = seen {
            return self.seen.remove(index);
        }
        let waiting = async {
            loop {
                let update = self.updates.recv().await.unwrap();
                if is_it(&update) {
                    return update;
                }
                self.seen.push(update);
            }
        };
        let found = timeout(SOON, waiting).await.ok();
        found.unwrap_or_else(|| panic!("no {what}: {:?}", self.seen))
    }

    /// Wait for a notice with this text in it.
    async fn notice(&mut self, part: &str) -> SeenNotice {
        let is_it = |notice: &SeenNotice| notice.message.contains(part);
        let update = self
            .update(part, |update| {
                notices(vec![update.clone()]).iter().any(is_it)
            })
            .await;
        notices(vec![update]).remove(0)
    }

    /// Wait until a turn has ended with an answer.
    async fn turn(&mut self) {
        self.update("end of a turn", |update| {
            matches!(
                update,
                InteractiveRuntimeUpdate::Engine(EngineEvent::TurnCompleted { .. })
            )
        })
        .await;
    }

    /// End the worker, and return its folder.
    async fn stop(self) -> PathBuf {
        self.shutdown.send_replace(true);
        timeout(SOON, self.task).await.unwrap().unwrap();
        self.dir
    }

    async fn close(self) {
        fs::remove_dir_all(self.stop().await).unwrap();
    }
}

fn spawn(name: &str, task: &str) -> Reply {
    Reply::call("swarm", json!({"op": "add", "member": name, "task": task}))
}

#[tokio::test]
async fn both_names_of_the_command_do_the_same() {
    let model = ScriptedModel::start(|_| Reply::text(ANSWER));
    let mut worker = worker("swarm-names", &model, "none");
    worker.start().await;
    for (command, level, part) in [
        ("", NoticeLevel::Info, "member"),
        ("status", NoticeLevel::Info, "operator"),
        ("help", NoticeLevel::Info, "token invite"),
        ("channel", NoticeLevel::Info, "#main"),
        ("read #main", NoticeLevel::Info, "no messages"),
        ("read", NoticeLevel::Info, "nothing new"),
        ("peers", NoticeLevel::Info, "no other node"),
        ("policy", NoticeLevel::Info, "policy"),
        ("token show", NoticeLevel::Info, ""),
        ("channel join #main", NoticeLevel::Success, "#main"),
        ("kill Nobody", NoticeLevel::Warning, "no member `Nobody`"),
        ("add main work", NoticeLevel::Warning, "`main`"),
        ("post #main", NoticeLevel::Warning, "`text` is missing"),
        ("fly", NoticeLevel::Warning, "there is no `fly`"),
    ] {
        let swarm = worker.run(&format!("/swarm {command}")).await;
        assert_eq!(swarm.len(), 1, "{command}: {swarm:?}");
        assert_eq!(swarm[0].level, level, "{command}: {swarm:?}");
        assert!(swarm[0].message.contains(part), "{command}: {swarm:?}");
        assert_eq!(worker.run(&format!("/mesh {command}")).await, swarm);
        assert_eq!(worker.run(&format!("/MESH  {command}")).await, swarm);
    }
    assert!(model.requests().is_empty(), "no command is a prompt");
    worker.close().await;
}

#[tokio::test]
async fn the_chat_shows_channels_and_takes_messages() {
    let model = ScriptedModel::start(|_| Reply::text(ANSWER));
    let mut worker = worker("swarm-chat", &model, "none");
    worker.start().await;
    for (command, level, parts) in [
        (
            "/irc",
            NoticeLevel::Info,
            &["#main  2 members", "Nobody has written to #main"][..],
        ),
        (
            "/irc #main hello there",
            NoticeLevel::Success,
            &["#main you: hello there"],
        ),
        (
            "/irc create #ops where the work goes",
            NoticeLevel::Success,
            &["#ops is open"],
        ),
        (
            "/irc #ops who is @Nobody ?",
            NoticeLevel::Success,
            &["Nobody here has the name @Nobody"],
        ),
        (
            "/irc read #ops",
            NoticeLevel::Info,
            &[
                "where the work goes",
                "operator (just now): who is @Nobody ?",
            ],
        ),
        (
            "/irc part #ops",
            NoticeLevel::Success,
            &["You have left #ops"],
        ),
        (
            "/irc",
            NoticeLevel::Info,
            &["you have left it", "operator: hello there (just now)"],
        ),
        ("/irc join #ops", NoticeLevel::Success, &["You are in #ops"]),
        ("/irc join #ops", NoticeLevel::Info, &["already"]),
        (
            "/irc who",
            NoticeLevel::Info,
            &["main: idle · #main", "operator: idle · #main #ops"],
        ),
        (
            "/irc @main what is up?",
            NoticeLevel::Success,
            &["→ main you: what is up?", "main starts to work on it."],
        ),
        (
            "/irc @Nobody hi",
            NoticeLevel::Warning,
            &["no member `Nobody`"],
        ),
        (
            "/irc join #nowhere",
            NoticeLevel::Warning,
            &["no channel `#nowhere`"],
        ),
        (
            "/irc part #nowhere",
            NoticeLevel::Warning,
            &["no channel `#nowhere`"],
        ),
        (
            "/irc hello",
            NoticeLevel::Warning,
            &["There is no `/irc hello`"],
        ),
    ] {
        let text = worker.answer(command, level).await;
        for part in parts {
            assert!(text.contains(part), "{command}: {part}: {text}");
        }
    }
    worker.close().await;
}

/// The user starts a subagent. Its result comes to them, and the main agent knows of it.
#[tokio::test]
async fn the_user_starts_a_subagent_and_sees_what_it_does() {
    let model =
        ScriptedModel::start(
            |request| match (request.subagent(), request.outputs().len()) {
                (Some(_), 0) => Reply::call(
                    "swarm",
                    json!({"op": "post", "to": "#main", "text": "\u{1b}[2J\u{202e}Looking"}),
                ),
                (Some(_), _) => Reply::text("It is in src/parser.rs.\nLine 7."),
                (None, _) => Reply::text(ANSWER),
            },
        );
    let mut program = Box::pin(Program::start(worker("swarm-user", &model, "mesh"))).await;
    program
        .command("/swarm add Scout --role \"code reader\" find the parser")
        .await;
    program.notice("Scout (code reader) has started.").await;
    let post = program.notice("#main Scout: ").await;
    assert_eq!(post.level, NoticeLevel::Info);
    assert_eq!(post.message, "#main Scout: Looking");
    let result = program.notice("Scout has finished:").await;
    assert_eq!(result.level, NoticeLevel::Success);
    // Its lines have a mark, so they do not look like those of the program.
    assert_eq!(
        result.message,
        "Scout has finished:\n│ It is in src/parser.rs.\n│ Line 7."
    );

    program.prompt("What did Scout find?").await;
    program.turn().await;
    let requests = model.requests();
    let main = requests.last().unwrap();
    assert!(main.subagent().is_none(), "nobody has asked the main agent");
    for part in [
        "What did Scout find?",
        "operator wrote to Scout",
        "find the parser",
        "Scout wrote to operator",
        "Line 7.",
    ] {
        assert!(main.last().contains(part), "{part}: {main:?}");
    }

    program.command("/swarm kill Scout").await;
    program.notice("Scout was ended.").await;
    program.close().await;
}

/// The main agent ends its turn while a subagent works. The result starts its next turn, and
/// commands about the swarm do not wait for the end of a turn.
#[tokio::test]
async fn a_result_starts_a_turn_and_commands_work_beside_it() {
    let model = ScriptedModel::start(|request| {
        match (request.subagent(), request.last()) {
            (Some(_), _) => Reply::text("The parser has two bugs."),
            (None, "start") => spawn("Scout", "Look for bugs."),
            (None, text) if text.contains("Scout has started") => Reply::text("Scout works."),
            // This turn goes on until somebody stops it.
            (None, text) if text.contains("two bugs") => Reply::Hang,
            (None, _) => Reply::text(ANSWER),
        }
    });
    let mut program = Box::pin(Program::start(worker("swarm-turns", &model, "mesh"))).await;
    program.prompt("start").await;
    program.turn().await;
    let result = program.notice("Scout has finished: ").await;
    assert!(result.message.contains("two bugs"), "{result:?}");
    program
        .update("second turn", |update| {
            matches!(
                update,
                InteractiveRuntimeUpdate::Engine(EngineEvent::AssistantTextDelta { delta, .. })
                    if delta.contains("Let me see")
            )
        })
        .await;

    program.command("/irc #main how is it going?").await;
    program.notice("you: how is it going?").await;
    program.command("/mesh status").await;
    let status = program.notice("member").await;
    assert!(status.message.contains("main      working"), "{status:?}");
    // Other commands wait for the turn, and those behind them do so too.
    program.command("/status").await;
    program.command("/irc who").await;
    program.command("/irc @main stop").await;
    let steered = timeout(Duration::from_millis(300), program.notice("Who is there")).await;
    assert!(steered.is_err(), "{:?}", program.seen);
    program.close().await;
    model.wait_until_stopped(1);
}

/// Writes down what it is asked.
#[derive(Clone, Default)]
struct Witness(Arc<Mutex<Vec<String>>>);

#[async_trait]
impl TrustedApprovalChannel for Witness {
    async fn request_approval(&self, req: ApprovalRequest) -> Result<ApprovalDecision, SdkError> {
        self.0.lock().unwrap().push(req.summary.clone());
        AutoApproveTrustedChannel.request_approval(req).await
    }
}

/// Another machine starts a subagent here. It can read the workspace and nothing else, although the
/// user of this machine is never asked.
#[tokio::test]
async fn a_subagent_of_another_machine_only_reads() {
    let model = ScriptedModel::start(|request| match request.outputs().len() {
        0 => Reply::Call(vec![
            (
                "read_file",
                json!({"root_handle": "workspace", "path": "notes.txt"}),
            ),
            (
                "read_file",
                json!({"root_handle": "workspace", "path": "private/key"}),
            ),
            ("edit", json!({"patch": "[notes.txt#0000]\nCUT 1.=1\n"})),
            (
                "swarm",
                json!({"op": "add", "member": "Helper", "task": "Look."}),
            ),
        ]),
        _ => Reply::Text(format!("I have read this: {}", request.outputs()[0])),
    });
    let mut worker = networked(worker("swarm-guest", &model, "files,edit,board,mesh"));
    worker.state.cfg.restricted_paths = vec!["private".to_owned()];
    worker.state.approval_impl = Arc::new(AutoApproveTrustedChannel);
    worker.state.opts.auto_approve = true;
    let workspace = worker.dir.join("workspace");
    fs::create_dir_all(workspace.join("private")).unwrap();
    fs::write(workspace.join("notes.txt"), "remember the milk\n").unwrap();
    fs::write(workspace.join("private/key"), "top secret\n").unwrap();
    let address = start_networked(&mut worker).await;
    let mut program = Program::of(worker);

    let laptop = join_laptop(&mut program, &address, None).await;
    let bus = laptop.node().bus();
    let boss = bus.register(MemberSpec::main()).unwrap();
    program.notice("The node laptop is connected.").await;
    let scout: MemberRef = "desk/Scout".parse().unwrap();
    bus.spawn(
        &MemberId::main(),
        SpawnRequest {
            member: scout,
            role: "reader".parse().unwrap(),
            model: None,
            task: "Read the notes.".parse().unwrap(),
            channels: std::collections::BTreeSet::new(),
            capabilities: oms_mesh::caps::MeshCap::worker(),
        },
    )
    .await
    .unwrap();
    let started = program.notice("has started Scout").await;
    assert!(started.message.contains("only read"), "{started:?}");
    let answer = timeout(SOON, boss.next_event()).await.unwrap().unwrap();
    let MemberEvent::Wake(turn) = answer else {
        panic!("an answer was expected: {answer:?}");
    };
    let text = turn.messages[0].body.as_str();
    assert!(text.contains("remember the milk"), "{text}");

    let scout = model.requests_of("Scout").pop().unwrap();
    let mut tools = scout.tools();
    tools.sort_unstable();
    assert_eq!(
        tools,
        [
            "glob",
            "grep",
            "list_dir",
            "mesh",
            "read_file",
            "swarm",
            "tree"
        ]
    );
    let outputs = scout.outputs();
    for (index, refusal) in [
        // Nobody is asked here, so the answer is no.
        (1, "approval denied"),
        (2, "`edit` is not registered"),
        (3, "requested capabilities exceed"),
    ] {
        assert!(outputs[index].contains(refusal), "{refusal}: {outputs:?}");
    }
    drop(laptop);
    program.close().await;
}

/// Says who shall start, and never starts anybody.
struct Sleeper(mpsc::UnboundedSender<String>);

#[async_trait]
impl WorkerHost for Sleeper {
    async fn start(&self, worker: MemberHandle) -> Result<(), MeshError> {
        self.0.send(worker.id().to_string()).unwrap();
        pending().await
    }
}

/// A command for a machine that does not answer keeps neither the user nor the end waiting.
#[tokio::test]
async fn a_machine_that_does_not_answer_stops_nothing() {
    let model = ScriptedModel::start(|_| Reply::text(ANSWER));
    let mut worker = networked(worker("swarm-hangs", &model, "none"));
    let address = start_networked(&mut worker).await;
    let mut program = Program::of(worker);
    let (started_tx, mut started) = mpsc::unbounded_channel();
    let sleeper = Arc::new(Sleeper(started_tx));
    let laptop = join_laptop(&mut program, &address, Some(sleeper)).await;
    let _boss = laptop.node().bus().register(MemberSpec::main()).unwrap();
    program.notice("The node laptop is connected.").await;

    for number in 0..MAX_ERRANDS {
        program
            .command(&format!("/swarm add laptop/Scout{number} look"))
            .await;
        timeout(SOON, started.recv()).await.unwrap().unwrap();
    }
    program.command("/swarm add laptop/Late look").await;
    let refused = program.notice("still wait for other nodes").await;
    assert_eq!(refused.level, NoticeLevel::Warning);
    program.command("/swarm status").await;
    program.notice("node desk").await;
    program.prompt("hello").await;
    program.turn().await;

    // Another runtime gets no answers for the one before, and has room for commands again.
    program.command("/model second").await;
    let ended = program.notice("The runtime has ended before").await;
    assert!(ended.message.contains("8 commands"), "{ended:?}");
    program.command("/swarm add laptop/Last look").await;
    let last = timeout(SOON, started.recv()).await.unwrap().unwrap();
    assert_eq!(last, "Last");

    let change = WorkerRequest::ChangeSetting {
        key: SettingKey::Theme,
        change: SettingChange {
            number: 1,
            value: "light".to_owned(),
        },
    };
    program.requests.send(change).await.unwrap();
    let dir = program.stop().await;
    let saved = OmsNextConfig::load_from_path(&dir.join("config.toml")).unwrap();
    assert_eq!(saved.theme, "light");
    drop(laptop);
    fs::remove_dir_all(&dir).unwrap();
}

/// The approval of a subagent goes to the same place as that of the main agent, with its name.
#[tokio::test]
async fn a_subagent_asks_at_the_same_place_with_its_name() {
    let model =
        ScriptedModel::start(
            |request| match (request.subagent(), request.outputs().len()) {
                (Some(_), 0) => {
                    Reply::call("board", json!({"op": "new_thread", "title": "Builds"}))
                }
                (Some(_), _) => Reply::Text(format!("It said: {}", request.last())),
                (None, _) => Reply::text(ANSWER),
            },
        );
    for is_allowed in [true, false] {
        let witness = Witness::default();
        let mut worker = worker("swarm-asks", &model, "board,mesh");
        worker.state.approval_impl = if is_allowed {
            Arc::new(witness.clone())
        } else {
            Arc::new(DenyAllApprovalChannel::default())
        };
        let mut program = Box::pin(Program::start(worker)).await;
        program.command("/swarm add Scout open a thread").await;
        let result = program.notice("Scout has finished:").await;
        let part = if is_allowed {
            "Created thread"
        } else {
            "approval denied"
        };
        assert!(result.message.contains(part), "{result:?}");
        let asked = witness.0.lock().unwrap().clone();
        assert_eq!(asked.len(), usize::from(is_allowed), "{asked:?}");
        for summary in asked {
            assert!(summary.starts_with("Subagent Scout: "), "{summary}");
        }
        program.close().await;
    }
}
