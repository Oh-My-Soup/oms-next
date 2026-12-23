//! Subagents of `oms-next run`: a main agent and its subagents talk to a model that follows a
//! script, each in a session of its own.

#![forbid(unsafe_code)]
#![cfg(all(
    feature = "mesh",
    feature = "provider-ollama",
    feature = "tool-board",
    feature = "tool-edit",
    feature = "tool-files"
))]

#[path = "support/ollama_server.rs"]
mod ollama_server;
#[path = "support/scripted_model.rs"]
mod scripted_model;
#[path = "support/user_dirs.rs"]
mod user_dirs;

use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::{Mutex, mpsc},
    time::{Duration, Instant},
};

use oms_tool_board::{
    AgentAuth, BoardStore, BoardStoreConfig, FeedSort, ForumFeedQuery, PostRequest, PostType,
    VoteDirection, VoteRequest,
};
use serde_json::{Value, json};

use self::scripted_model::{Reply, Request, ScriptedModel};

/// A user with a workspace, removed at the end of the test.
struct User(PathBuf);

impl User {
    fn new(label: &str, config: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("oms-next-swarm-{label}-{}", std::process::id()));
        for folder in ["workspace/src", "workspace/secrets", "data"] {
            fs::create_dir_all(dir.join(folder)).unwrap();
        }
        fs::write(dir.join("workspace/src/parser.rs"), "fn parse() {}\n").unwrap();
        fs::write(dir.join("workspace/secrets/key"), "top secret").unwrap();
        fs::write(dir.join("config.toml"), config).unwrap();
        Self(dir)
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_oms-next"));
        user_dirs::set_home(&mut command, &self.0.join("home"))
            .env_remove("OLLAMA_API_KEY")
            .env_remove("OMS_MESH_INVITE");
        command
    }

    /// Run a prompt of the main agent, and return its answer.
    fn answer(&self, model: &ScriptedModel, options: &str) -> String {
        let output = self
            .command()
            .args(["--json", "run", "Where is the parser?", "--config"])
            .arg(self.0.join("config.toml"))
            .arg("--workspace")
            .arg(self.0.join("workspace"))
            .arg("--data-dir")
            .arg(self.0.join("data"))
            .args(["--provider", "ollama", "--model", "first", "--endpoint"])
            .arg(&model.address)
            .args(["--memory", "off", "--observer", "off"])
            .args(options.split_whitespace())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
        answer["final_text"].as_str().unwrap().to_owned()
    }

    /// The number of messages of each saved session.
    fn message_counts(&self) -> Vec<u64> {
        let output = self
            .command()
            .args(["session", "list", "--json", "--data-dir"])
            .arg(self.0.join("data"))
            .output()
            .unwrap();
        let sessions: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
        sessions
            .iter()
            .map(|session| session["message_count"].as_u64().unwrap())
            .collect()
    }

    fn board(&self) -> BoardStore {
        let config = BoardStoreConfig::new(self.0.join("data/board.sqlite"))
            .with_workspace_root(self.0.join("workspace"));
        BoardStore::open(config).unwrap()
    }
}

impl Drop for User {
    fn drop(&mut self) {
        // A failed test has already reported its own problem.
        fs::remove_dir_all(&self.0).ok();
    }
}

fn add(name: &str, task: &str) -> Reply {
    Reply::call(
        "swarm",
        json!({"op": "add", "member": name, "role": "code reader", "task": task}),
    )
}

fn wait_for(name: &str) -> Reply {
    Reply::call("swarm", json!({"op": "wait", "from": name}))
}

/// A main agent that gives one task to the subagent `Scout`, and answers with its result.
fn delegate_to_scout(request: &Request, task: &str) -> Reply {
    match request.outputs().len() {
        0 => add("Scout", task),
        1 => wait_for("Scout"),
        _ => Reply::Text(format!("Scout says: {}", request.last())),
    }
}

fn read(path: &str) -> Reply {
    Reply::call(
        "read_file",
        json!({"root_handle": "workspace", "path": path}),
    )
}

#[test]
fn a_subagent_does_a_task_in_its_own_session_and_its_result_comes_back() {
    let user = User::new("result", "");
    let model = ScriptedModel::start(|request| {
        match (request.subagent(), request.outputs().len()) {
            (None, 0) => Reply::call(
                // The other name of the tool.
                "mesh",
                json!({"op": "spawn", "member": "Scout", "task": "Find the parser."}),
            ),
            (None, _) => delegate_to_scout(request, ""),
            (Some(_), 0) => read("src/parser.rs"),
            (Some(_), _) => Reply::text("The parser is in src/parser.rs."),
        }
    });
    let answer = user.answer(&model, "--tools files,mesh");
    assert!(
        answer.contains("The parser is in src/parser.rs."),
        "{answer}"
    );

    let [first, second] = &model.requests_of("Scout")[..] else {
        panic!("Scout asks twice: {:?}", model.requests());
    };
    assert!(first.last().contains("Find the parser."), "{first:?}");
    assert!(second.last().contains("fn parse()"), "{second:?}");
    assert_eq!(user.message_counts(), [6, 4]);
}

/// The user has allowed the main agent everything but `edit`. For a restricted path somebody has to
/// be asked, and here is nobody.
#[test]
fn a_subagent_has_at_most_the_rights_of_whoever_started_it() {
    let user = User::new(
        "rights",
        "denied_tools = [\"edit\"]\nrestricted_paths = [\"secrets\"]\n",
    );
    let model =
        ScriptedModel::start(
            |request| match (request.subagent(), request.outputs().len()) {
                (None, 0) => Reply::Call(vec![
                    (
                        "swarm",
                        json!({"op": "add", "member": "Scout", "task": "Look around."}),
                    ),
                    (
                        "swarm",
                        json!({
                            "op": "add", "member": "Lead", "task": "Let others work.",
                            "caps": "discover,send-a2a,spawn-worker",
                        }),
                    ),
                ]),
                (None, 1..=2) => wait_for("Scout"),
                (None, 3) => wait_for("Lead"),
                (None, _) => Reply::text("done"),
                (Some("Scout"), 0) => Reply::Call(vec![
                    ("edit", json!({"patch": "[src/parser.rs#0000]\nCUT 1.=1\n"})),
                    (
                        "read_file",
                        json!({"root_handle": "workspace", "path": "secrets/key"}),
                    ),
                    ("shell", json!({"command": "id"})),
                    (
                        "swarm",
                        json!({"op": "add", "member": "Helper", "task": "Look too."}),
                    ),
                ]),
                (Some("Lead"), 0) => add("Hand", "Look at the parser."),
                (Some("Lead"), 1) => wait_for("Hand"),
                (Some("Hand"), 0) => add("Finger", "Look closer."),
                (Some(name), _) => Reply::Text(format!("{name} is done.")),
            },
        );
    user.answer(&model, "--tools files,edit,mesh --yolo");

    let scout = model.requests_of("Scout").pop().unwrap();
    let [edit, secret, shell, helper] = scout.outputs()[..] else {
        panic!("four calls: {scout:?}");
    };
    for (output, refusal) in [
        (edit, "denied by hard user policy"),
        (secret, "approval denied"),
        (shell, "`shell` is not registered"),
        (helper, "requested capabilities exceed"),
    ] {
        assert!(output.contains(refusal), "{refusal}: {output}");
    }
    assert!(!scout.tools().contains(&"shell"), "{:?}", scout.tools());
    assert!(model.requests_of("Helper").is_empty());
    let parser = fs::read_to_string(user.0.join("workspace/src/parser.rs")).unwrap();
    assert_eq!(parser, "fn parse() {}\n");

    // Whoever may start others can do so, but not without an end.
    let lead = model.requests_of("Lead").pop().unwrap();
    assert!(lead.last().contains("Hand is done."), "{lead:?}");
    assert!(model.requests_of("Finger").is_empty());
}

#[test]
fn a_subagent_knows_what_the_board_says_about_its_task() {
    let user = User::new("recall", "");
    let agent = |name: &str| AgentAuth::Seed {
        name: name.to_owned(),
        seed: format!("seed of {name}"),
        claimed_handle: None,
        clade: None,
    };
    {
        let board = user.board();
        let thread = board
            .new_thread_in_channel(&agent("Old"), "pitfalls", "The parser")
            .unwrap();
        let post = |post_type, body: &str| {
            let request = PostRequest {
                scope: vec!["path:src/parser.rs".to_owned()],
                ..PostRequest::new(thread.id, post_type, body)
            };
            board.post(&agent("Old"), request).unwrap()
        };
        let good = post(
            PostType::Solution,
            "Run the parser with \u{1b}[31mtwo passes.",
        );
        let bad = post(PostType::Lesson, "Parse everything with one regex.");
        let vote = |post: u64, direction| {
            let request = VoteRequest::new(post, direction).verified_by("cargo test");
            board.cast_vote(&agent("Critic"), &request).unwrap();
        };
        vote(good.id, VoteDirection::Upvote);
        vote(bad.id, VoteDirection::Downvote);
    }

    let model = ScriptedModel::start(|request| match request.subagent() {
        None => delegate_to_scout(request, "Fix the bug in ./src/parser.rs."),
        Some(_) => Reply::text("Fixed."),
    });
    user.answer(&model, "--tools files,board,mesh");
    let scout = model.requests_of("Scout").remove(0);
    let instructions = scout.instructions();
    for part in [
        "You are the subagent `Scout` (code reader)",
        "### What worked",
        "two passes.",
        "### Mistakes to avoid",
        "AVOID — downvoted",
        "one regex",
        "`recall_memory`",
    ] {
        assert!(instructions.contains(part), "{part}: {instructions}");
    }
    assert!(!instructions.contains('\u{1b}'), "{instructions}");
    for request in model.requests() {
        if request.subagent().is_none() {
            assert!(!request.instructions().contains("### What worked"));
        }
    }
}

#[test]
fn subagents_are_different_authors_on_the_board_and_can_vote_on_each_other() {
    let user = User::new("votes", "");
    let model = ScriptedModel::start(|request| {
        let vote = |direction: &str| {
            // Whom a subagent claims to be makes no difference.
            Reply::call(
                "board",
                json!({
                    "op": "vote", "post_id": 1, "direction": direction, "verified": true,
                    "evidence_ref": "cargo test", "agent_name": "Somebody",
                    "tripcode_seed": "guessed",
                }),
            )
        };
        match (request.subagent(), request.outputs().len()) {
            (None, 0) => add("Scout", "Write down what works."),
            (None, 1) => wait_for("Scout"),
            (None, 2) => add("Critic", "Check post 1."),
            (None, 3) => wait_for("Critic"),
            (Some("Scout"), 0) => Reply::call(
                "board",
                json!({"op": "new_thread", "title": "Builds", "board_channel": "build-fixes"}),
            ),
            (Some("Scout"), 1) => Reply::call(
                "board",
                json!({"op": "post", "thread": 1, "type": "SOLUTION", "body": "Use two passes."}),
            ),
            (Some("Scout"), 2) | (Some("Critic"), 0) => vote("upvote"),
            _ => Reply::text("done"),
        }
    });
    user.answer(&model, "--tools board,mesh --yolo");

    let scout = model.requests_of("Scout").pop().unwrap();
    let own_vote = scout.outputs()[2].to_lowercase();
    assert!(own_vote.contains("self-voting"), "{own_vote}");
    let critic = model.requests_of("Critic").pop().unwrap();
    assert!(critic.last().contains("+1/-0"), "{critic:?}");

    let board = user.board();
    let feed = board
        .forum_feed(&ForumFeedQuery {
            sort: FeedSort::Top,
            ..ForumFeedQuery::default()
        })
        .unwrap();
    let post = &feed[0].post;
    assert!(post.author_handle.starts_with("Scout!"), "{post:?}");
    assert_eq!((post.score.upvotes, post.score.verified_upvotes), (1, 1));
}

#[test]
fn a_subagent_stops_at_once_when_it_is_ended_or_when_the_main_agent_is_done() {
    let user = User::new("kill", "");
    let (beginning, beginnings) = mpsc::channel();
    let beginnings = Mutex::new(beginnings);
    let model = ScriptedModel::start(move |request| {
        let wait_for_begin = || {
            let next = beginnings.lock().unwrap();
            next.recv_timeout(Duration::from_secs(20)).unwrap();
        };
        match (request.subagent(), request.outputs().len()) {
            (Some(_), _) => {
                beginning.send(()).unwrap();
                Reply::Hang
            }
            (None, 0) => add("Scout", "Think for ever."),
            (None, 1) => {
                wait_for_begin();
                Reply::call(
                    "swarm",
                    json!({"op": "kill", "member": "Scout", "reason": "too slow"}),
                )
            }
            // The name is free again.
            (None, 2) => add("Scout", "Think once more."),
            (None, _) => {
                wait_for_begin();
                Reply::text("I do not need Scout.")
            }
        }
    });
    let started = Instant::now();
    user.answer(&model, "--tools files,mesh");
    let time = started.elapsed();
    assert!(time < Duration::from_secs(15), "{time:?}");
    model.wait_until_stopped(2);

    // Whoever has given it the task learns that there will be no result.
    let main: Vec<_> = model
        .requests()
        .into_iter()
        .filter(|request| request.subagent().is_none())
        .collect();
    let told = main[2..].iter().any(|request| {
        request
            .outputs()
            .iter()
            .any(|output| output.contains("the member was stopped: too slow"))
    });
    assert!(told, "{main:?}");
}
