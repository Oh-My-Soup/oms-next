//! What the slash commands and the settings do to a running session, its files and the interface.

use std::fs;

use oms_contracts::{
    BranchId, CanonicalMessage, ContentBlock, EffectId, EffectLifecycleState, EngineEvent,
    EngineId, LeaseEpoch, MessageRole, SessionHeader, SessionId, StorageFence,
};
use oms_frontend_tui::{
    ApprovalIndicator, BUILTIN_SLASH_COMMANDS, InteractiveRuntimeUpdate, KeybindingProfile,
    KeybindingScope, NoticeLevel, SettingKey, SetupAuthMethod, SetupWizardResult, SlashCommandSpec,
    SymbolPreset, ThinkingEffort, TuiAction, WorkerRequest,
};
use oms_platform_user::canonicalize;
use oms_sdk::SessionStore as _;
use oms_storage_sqlite::SqliteSessionStore;
use tokio::sync::{mpsc, watch};

use super::{
    TuiWorkerState,
    live_stack::teardown_live_stack,
    prompt::{TurnInput, handle_turn},
    stack_switch::SessionTarget,
    test_worker::{ANSWER, SeenNotice, TestWorker, notices},
    worker::run_worker,
};
use crate::config::{ApprovalModeChoice, ExecutionModeChoice, OmsNextConfig, ShellSandboxChoice};

fn open_ids(state: &TuiWorkerState) -> (u64, u64) {
    let (session_id, branch_id) = state.open_session().unwrap();
    (session_id.as_u64(), branch_id.as_u64())
}

/// The questions in the history that replaced the transcript of the interface, if one did.
fn shown_questions(updates: &[InteractiveRuntimeUpdate]) -> Option<Vec<String>> {
    updates.iter().rev().find_map(|update| match update {
        InteractiveRuntimeUpdate::HydrateTranscript { messages, omitted } => {
            assert_eq!(*omitted, 0);
            Some(questions(messages))
        }
        _ => None,
    })
}

fn questions(messages: &[CanonicalMessage]) -> Vec<String> {
    messages
        .iter()
        .filter(|message| message.role == MessageRole::User)
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// Run a command that opens a session or branch. Returns what the interface shows then.
async fn open(worker: &mut TestWorker, command: &str) -> (Vec<String>, Vec<SeenNotice>) {
    worker.updates();
    let mut updates = Vec::new();
    for notice in worker.run_keeping(command, &mut updates).await {
        assert_ne!(notice.level, NoticeLevel::Error, "{command}: {notice:?}");
    }
    let shown = shown_questions(&updates).unwrap_or_else(|| panic!("{command} shows no history"));
    let (session_id, branch_id) = worker.state.open_session().unwrap();
    let dock = updates.iter().rev().find_map(|update| match update {
        InteractiveRuntimeUpdate::Engine(EngineEvent::SessionReady {
            session_id,
            branch_id,
            ..
        }) => Some((*session_id, *branch_id)),
        _ => None,
    });
    assert_eq!(dock, Some((session_id, branch_id)), "{command}");
    // A notice in front of the history would be gone at once.
    let history = updates
        .iter()
        .position(|update| matches!(update, InteractiveRuntimeUpdate::HydrateTranscript { .. }));
    let first_notice = updates
        .iter()
        .position(|update| matches!(update, InteractiveRuntimeUpdate::Notice { .. }));
    assert!(history < first_notice, "{command}");
    (shown, notices(updates))
}

fn session_store(worker: &TestWorker) -> SqliteSessionStore {
    SqliteSessionStore::open(worker.dir.join("data/sessions.sqlite")).unwrap()
}

fn first_session(store: &SqliteSessionStore) -> SessionHeader {
    let summary = store.load_session_summary(SessionId::new(1)).unwrap();
    summary.unwrap().header
}

/// The right to change a session that has this header.
fn fence_of(header: &SessionHeader) -> StorageFence {
    StorageFence {
        session_id: header.session_id,
        branch_id: header.active_branch_id,
        writer_id: header.lease_holder,
        expected_lease_epoch: header.lease_epoch,
        expected_rev: header.revision,
    }
}

/// Send the first session on its way to another database.
fn freeze_first_session(store: &SqliteSessionStore) {
    let fence = fence_of(&first_session(store));
    store
        .set_move_state(fence.session_id, &fence, true)
        .unwrap();
}

/// Give the first session the highest epoch that can be stored, so that nobody can take it over.
fn use_up_epochs_of_first_session(store: &SqliteSessionStore) {
    let writer_id = store.allocate_engine_id().unwrap();
    let last = LeaseEpoch::new(i64::MAX.unsigned_abs());
    store
        .replace_lease(SessionId::new(1), writer_id, last)
        .unwrap();
}

/// Close the runtime. The session stays the one that is open.
async fn stop_model(worker: &mut TestWorker) {
    let live = worker.state.active.take();
    assert_eq!(Box::pin(teardown_live_stack(live)).await, None);
}

/// Go on as if the program was started with `--offline`.
async fn go_offline(worker: &mut TestWorker) {
    stop_model(worker).await;
    worker.state.offline = true;
    worker.state.offline_reason = Some("offline".to_owned());
}

#[tokio::test]
async fn sessions_are_named_left_and_resumed() {
    let mut worker = TestWorker::new("sessions");
    worker.start().await;
    assert_eq!(open_ids(&worker.state), (1, 1));
    let text = worker.answer("/new", NoticeLevel::Info).await;
    assert!(text.contains("new already"), "{text}");

    worker.prompt("first question").await;
    let text = worker
        .answer("/rename  The \n parser ", NoticeLevel::Success)
        .await;
    assert!(text.contains("#1 “The parser”"), "{text}");

    let (shown, notices) = open(&mut worker, "/new").await;
    assert_eq!(shown, [] as [String; 0]);
    assert!(notices[0].message.contains("“The parser”"), "{notices:?}");
    assert_eq!(open_ids(&worker.state), (2, 1));
    worker.prompt("second question").await;
    worker.prompt("third question").await;

    let (shown, notices) = open(&mut worker, "/resume last").await;
    assert_eq!(shown, ["first question"]);
    assert_eq!(open_ids(&worker.state), (1, 1));
    assert_eq!(notices[0].level, NoticeLevel::Success);
    assert!(
        notices[0].message.contains("“The parser” with 2 messages"),
        "{notices:?}"
    );
    let (shown, _) = open(&mut worker, "/resume #2").await;
    assert_eq!(shown, ["second question", "third question"]);

    // The resumed session goes on where it was.
    worker.prompt("fourth question").await;
    assert_eq!(questions(worker.stack().coordinator.transcript()).len(), 3);

    for (command, level) in [
        ("/resume 2", NoticeLevel::Info),
        ("/resume 9", NoticeLevel::Warning),
        ("/resume two", NoticeLevel::Warning),
        ("/rename", NoticeLevel::Warning),
    ] {
        worker.answer(command, level).await;
        assert_eq!(open_ids(&worker.state), (2, 1), "{command}");
    }
    worker.close().await;
}

#[tokio::test]
async fn the_picker_lists_used_sessions_and_marks_the_open_one() {
    let mut worker = TestWorker::new("picker");
    worker.start().await;
    worker.prompt("first question").await;
    open(&mut worker, "/new").await;
    worker.prompt("second question").await;
    worker.prompt("third question").await;
    // Nobody has used this one, so nobody wants to go back to it.
    open(&mut worker, "/new").await;

    worker.updates();
    let mut updates = Vec::new();
    worker.run_keeping("/resume", &mut updates).await;
    let listed: Vec<_> = updates
        .iter()
        .find_map(|update| match update {
            InteractiveRuntimeUpdate::Sessions { sessions, has_more } => {
                assert!(!has_more);
                Some(sessions)
            }
            _ => None,
        })
        .unwrap()
        .iter()
        .map(|session| {
            assert!(!session.is_elsewhere && !session.is_current);
            (
                session.session_id.as_u64(),
                session.turn_count,
                session.headline().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        listed,
        [
            (2, 2, "second question".to_owned()),
            (1, 1, "first question".to_owned())
        ]
    );
    worker.close().await;
}

#[tokio::test]
async fn a_session_that_cannot_be_opened_leaves_the_open_one_in_use() {
    let mut worker = TestWorker::new("frozen");
    worker.start().await;
    worker.prompt("first question").await;
    open(&mut worker, "/new").await;
    worker.prompt("second question").await;
    freeze_first_session(&session_store(&worker));

    let text = worker.answer("/resume 1", NoticeLevel::Warning).await;
    assert!(text.contains("frozen"), "{text}");
    assert_eq!(open_ids(&worker.state), (2, 1));
    worker.prompt("third question").await;
    assert_eq!(worker.stack().coordinator.transcript().len(), 4);
    worker.close().await;
}

/// The user goes on writing while a session opens. If it does not open, the text must not reach the
/// session that they wanted to leave.
#[tokio::test]
async fn what_was_sent_for_a_session_that_did_not_open_is_given_back() {
    // The first problem is found before the switch, and the second one by the new runtime.
    for label in ["missed-frozen", "missed-epoch"] {
        let make_unusable = if label == "missed-frozen" {
            freeze_first_session
        } else {
            use_up_epochs_of_first_session
        };
        let mut worker = TestWorker::new(label);
        worker.start().await;
        worker.prompt("first question").await;
        open(&mut worker, "/new").await;
        worker.prompt("second question").await;
        make_unusable(&session_store(&worker));
        worker.updates();

        let (dir, state, mut updates) = worker.into_parts();
        let (request_tx, requests) = mpsc::channel(8);
        for request in [
            WorkerRequest::Command("/resume 1".to_owned()),
            WorkerRequest::Prompt("only for session 1".to_owned()),
            WorkerRequest::Command("/rename Wrong".to_owned()),
            WorkerRequest::Command("/new".to_owned()),
            WorkerRequest::Prompt("third question".to_owned()),
        ] {
            request_tx.try_send(request).unwrap();
        }
        // The worker ends after the last request.
        drop(request_tx);
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let losses = Box::pin(run_worker(state, requests, shutdown_rx)).await;
        assert_eq!(losses, None);

        let seen = notices(std::iter::from_fn(|| updates.try_recv().ok()).collect());
        let given_back: Vec<_> = seen
            .iter()
            .filter(|notice| notice.message.contains("only for session 1"))
            .collect();
        assert_eq!(given_back.len(), 1, "{label}: {seen:?}");
        assert_eq!(given_back[0].level, NoticeLevel::Warning);
        assert!(given_back[0].message.contains("/rename Wrong"), "{seen:?}");
        assert!(!given_back[0].message.contains("third question"));

        let store = SqliteSessionStore::open(dir.join("data/sessions.sqlite")).unwrap();
        for (id, question) in [
            (1, "first question"),
            (2, "second question"),
            (3, "third question"),
        ] {
            let session_id = SessionId::new(id);
            let transcript = store
                .load_transcript(session_id, BranchId::initial())
                .await
                .unwrap();
            assert_eq!(questions(&transcript), [question], "{label}");
            let title = store.get_title(session_id).unwrap();
            assert_ne!(title.as_deref(), Some("Wrong"), "{label}");
        }
        drop(store);
        fs::remove_dir_all(&dir).unwrap();
    }
}

#[tokio::test]
async fn a_session_that_another_program_has_opened_can_be_resumed_here_again() {
    let mut worker = TestWorker::new("taken");
    worker.start().await;
    worker.prompt("first question").await;
    worker.answer("/resume 1", NoticeLevel::Info).await;
    let store = SqliteSessionStore::open(worker.dir.join("data/sessions.sqlite")).unwrap();
    let writer_id = store.allocate_engine_id().unwrap();
    store
        .replace_lease(SessionId::new(1), writer_id, LeaseEpoch::new(9))
        .unwrap();
    drop(store);
    worker.prompt("lost").await;
    assert_eq!(worker.stack().coordinator.transcript().len(), 2);

    let (shown, _) = open(&mut worker, "/resume 1").await;
    assert_eq!(shown, ["first question"]);
    worker.prompt("second question").await;
    assert_eq!(
        questions(worker.stack().coordinator.transcript()),
        ["first question", "second question"]
    );
    worker.close().await;
}

#[tokio::test]
async fn a_conversation_is_continued_in_two_branches_and_a_fork() {
    let mut worker = TestWorker::new("branches");
    worker.start().await;
    for command in ["/branch new", "/fork"] {
        let text = worker.answer(command, NoticeLevel::Warning).await;
        assert!(text.contains("nothing to copy"), "{command}: {text}");
    }
    worker.prompt("root").await;

    let (shown, _) = open(&mut worker, "/branch new").await;
    assert_eq!(shown, ["root"]);
    assert_eq!(open_ids(&worker.state), (1, 2));
    worker.prompt("only in branch 2").await;
    let (shown, _) = open(&mut worker, "/branch 1").await;
    assert_eq!(shown, ["root"], "the first branch did not change");
    let text = worker.answer("/branch", NoticeLevel::Info).await;
    assert!(text.contains("▸ branch 1 · 2 messages"), "{text}");
    assert!(text.contains("  branch 2 · 4 messages"), "{text}");
    assert!(text.contains("only in branch 2"), "{text}");
    for (command, level) in [
        ("/branch 1", NoticeLevel::Info),
        ("/branch 7", NoticeLevel::Warning),
    ] {
        worker.answer(command, level).await;
    }

    // A later resume opens the branch that was used last.
    open(&mut worker, "/branch 2").await;
    open(&mut worker, "/new").await;
    let (shown, _) = open(&mut worker, "/resume 1").await;
    assert_eq!(shown, ["root", "only in branch 2"]);
    assert_eq!(open_ids(&worker.state), (1, 2));

    let (shown, notices) = open(&mut worker, "/fork another way").await;
    assert_eq!(shown, ["root", "only in branch 2"]);
    let (fork, branch) = open_ids(&worker.state);
    assert_eq!((fork, branch), (3, 1));
    assert!(notices[0].message.contains("“another way”"), "{notices:?}");
    worker.prompt("only in the fork").await;

    let text = worker.answer("/tree", NoticeLevel::Info).await;
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[0].starts_with("#1 root · 4 messages"), "{text}");
    assert_eq!(
        lines[1],
        "   └─ #3 another way · 6 messages · from branch 2 ◂ open"
    );
    let text = worker.answer("/session", NoticeLevel::Info).await;
    assert!(text.contains("session #1, branch 2"), "{text}");
    worker.close().await;
}

/// The goal belongs to the session, and all of its branches are one session.
#[tokio::test]
async fn a_branch_keeps_the_goal_and_a_fork_starts_without_one() {
    let mut worker = TestWorker::new("branch-goal");
    worker.start().await;
    worker.prompt("root").await;
    worker.answer("/goal win", NoticeLevel::Success).await;
    let goal = |worker: &TestWorker| worker.state.opts.goal_override.clone();
    for command in ["/branch new", "/branch 1"] {
        open(&mut worker, command).await;
        assert_eq!(goal(&worker).as_deref(), Some("win"), "{command}");
    }
    go_offline(&mut worker).await;
    open(&mut worker, "/branch 2").await;
    assert_eq!(goal(&worker).as_deref(), Some("win"));
    open(&mut worker, "/fork").await;
    assert_eq!(goal(&worker), None);
    worker.close().await;
}

#[tokio::test]
async fn a_new_branch_that_does_not_open_is_named() {
    let mut worker = TestWorker::new("branch-saved");
    worker.start().await;
    worker.prompt("root").await;
    // Without the workspace neither the new nor the old runtime starts.
    let workspace = worker.dir.join("workspace");
    fs::remove_dir(&workspace).unwrap();
    let notices = worker.run("/branch new").await;
    let last = notices.last().unwrap();
    assert!(last.message.contains("`/branch 2`"), "{notices:?}");
    assert_eq!(open_ids(&worker.state), (1, 1));

    fs::create_dir(&workspace).unwrap();
    let (shown, _) = open(&mut worker, "/branch 2").await;
    assert_eq!(shown, ["root"]);
    assert_eq!(worker.stack().branch_id, BranchId::new(2));
    worker.close().await;
}

/// A copy would not know of a call without an outcome, so the model could repeat it there.
#[tokio::test]
async fn a_turn_that_was_cut_off_is_copied_only_after_a_model_has_ended_it() {
    let mut worker = TestWorker::new("open-work");
    worker.start().await;
    worker.prompt("root").await;
    go_offline(&mut worker).await;
    let store = session_store(&worker);
    let header = first_session(&store);
    let mut entry = store
        .load_journal(header.session_id)
        .await
        .unwrap()
        .pop()
        .unwrap();
    // The store gives it the next number.
    entry.journal_seq = 0;
    entry.effect_id = Some(EffectId::new(999));
    entry.logical_call_id = None;
    entry.state = EffectLifecycleState::DispatchCommitted;
    entry.payload_json = serde_json::Value::Null;
    store
        .append_journal_entry(&fence_of(&header), entry)
        .await
        .unwrap();

    for command in ["/branch new", "/fork"] {
        let text = worker.answer(command, NoticeLevel::Error).await;
        assert!(text.contains("Start a model first"), "{command}: {text}");
        assert_eq!(open_ids(&worker.state), (1, 1), "{command}");
    }
    assert_eq!(store.list_branches(header.session_id).unwrap().len(), 1);
    // Another program that has the session open can go on with it.
    assert_eq!(first_session(&store).lease_epoch, header.lease_epoch);
    drop(store);

    worker.run("/model first").await;
    open(&mut worker, "/branch new").await;
    assert_eq!(open_ids(&worker.state), (1, 2));
    worker.close().await;
}

/// The next model must not work towards the goal of the session before.
#[tokio::test]
async fn without_a_model_the_goal_and_the_usage_stay_with_their_session() {
    for (label, command, next_id) in [("new", "/new", 3), ("resume", "/resume 1", 1)] {
        let mut worker = TestWorker::new(&format!("offline-{label}"));
        worker.start().await;
        worker.prompt("first question").await;
        open(&mut worker, "/new").await;
        worker.prompt("second question").await;
        go_offline(&mut worker).await;
        worker.answer("/goal win", NoticeLevel::Success).await;

        worker.answer(command, NoticeLevel::Info).await;
        assert!(worker.state.active.is_none(), "{command}");
        assert_eq!(worker.state.opts.goal_override, None, "{command}");
        worker.answer("/model first", NoticeLevel::Success).await;
        assert_eq!(open_ids(&worker.state), (next_id, 1));
        assert_eq!(worker.state.opts.goal_override, None, "{command}");
        let usage = worker.answer("/usage", NoticeLevel::Info).await;
        assert!(usage.contains("Turns         0,"), "{command}: {usage}");
        worker.close().await;
    }
}

/// Only `--offline` means that no model is wanted.
#[tokio::test]
async fn after_a_failed_start_a_session_command_tries_again() {
    let mut worker = TestWorker::new("start-again");
    worker.start().await;
    worker.prompt("first question").await;
    let workspace = worker.dir.join("workspace");
    for (command, id) in [("/new", 2), ("/resume 1", 1)] {
        stop_model(&mut worker).await;
        fs::remove_dir(&workspace).unwrap();
        let notices = worker.run(command).await;
        assert!(
            notices.iter().any(|notice| notice.code == "SETUP"),
            "{notices:?}"
        );
        assert!(worker.state.active.is_none(), "{command}");

        fs::create_dir(&workspace).unwrap();
        open(&mut worker, command).await;
        assert_eq!(worker.stack().session_id, SessionId::new(id), "{command}");
    }
    worker.close().await;
}

#[tokio::test]
async fn without_a_model_a_session_can_be_read_named_and_copied() {
    let mut worker = TestWorker::new("offline");
    worker.start().await;
    worker.prompt("first question").await;
    go_offline(&mut worker).await;
    SessionTarget::New.select(&mut worker.state.opts);
    for command in ["/rename x", "/branch", "/fork", "/tree", "/export"] {
        worker.answer(command, NoticeLevel::Warning).await;
    }

    let (shown, notices) = open(&mut worker, "/resume 1").await;
    assert_eq!(shown, ["first question"]);
    assert_eq!(notices[0].level, NoticeLevel::Info);
    assert!(worker.state.active.is_none());
    worker.answer("/rename Offline", NoticeLevel::Success).await;
    open(&mut worker, "/branch new").await;
    assert_eq!(open_ids(&worker.state), (1, 2));
    let (_, notices) = open(&mut worker, "/fork").await;
    assert!(notices[0].message.contains("#2 “Offline”"), "{notices:?}");

    // The next model goes on with the session that is shown.
    worker.answer("/model first", NoticeLevel::Success).await;
    assert_eq!(open_ids(&worker.state), (2, 1));
    worker.prompt("second question").await;
    assert_eq!(worker.stack().coordinator.transcript().len(), 4);
    worker.close().await;
}

#[tokio::test]
async fn a_changed_setting_takes_effect_and_is_the_only_one_that_is_saved() {
    let mut worker = TestWorker::new("settings");
    // From the command line, so none of it belongs into the config.
    worker.state.opts.auto_approve = true;
    worker.state.launch.opts.auto_approve = true;
    worker.state.opts.approval_mode_override = Some(ApprovalModeChoice::Yolo);
    worker.state.launch.opts.approval_mode_override = Some(ApprovalModeChoice::Yolo);
    let mut before = worker.saved_config();
    before.denied_tools = vec!["ssh".to_owned()];
    before
        .save_to_path(&worker.dir.join("config.toml"))
        .unwrap();
    worker.start().await;
    worker.prompt("first question").await;

    let row = |worker: &TestWorker, key: SettingKey| {
        let settings = worker.settings();
        settings
            .rows
            .into_iter()
            .find(|row| row.key == key)
            .unwrap()
    };
    let mode = row(&worker, SettingKey::ApprovalMode);
    assert_eq!(mode.value, "yolo");
    assert!(mode.note.unwrap().contains("--auto-approve"));

    let notices = worker.change(SettingKey::ApprovalMode, "prompt-all").await;
    assert_eq!(notices[0].level, NoticeLevel::Success, "{notices:?}");
    assert!(notices[0].message.contains("config.toml"), "{notices:?}");
    let expected = OmsNextConfig {
        approval_mode: ApprovalModeChoice::PromptAll,
        ..before.clone()
    };
    assert_eq!(worker.saved_config(), expected);
    let text = fs::read_to_string(worker.dir.join("config.toml")).unwrap();
    assert!(!text.contains("auto_approve"), "{text}");
    let settings = worker.settings();
    assert_eq!(settings.approval, ApprovalIndicator::AutoApprove);
    assert_eq!(row(&worker, SettingKey::ApprovalMode).value, "prompt-all");
    assert_eq!(settings.applied_change, 1);

    // The new runtime has the same session.
    let notices = worker.change(SettingKey::ShellSandbox, "off").await;
    assert!(
        notices[0].message.contains("all your rights"),
        "{notices:?}"
    );
    assert_eq!(open_ids(&worker.state), (1, 1));
    assert_eq!(worker.stack().coordinator.transcript().len(), 2);
    let expected = OmsNextConfig {
        shell_sandbox: ShellSandboxChoice::Off,
        ..expected
    };
    assert_eq!(worker.saved_config(), expected);

    // The interface shows a new look itself.
    assert_eq!(worker.change(SettingKey::Theme, "light").await, []);
    assert_eq!(worker.saved_config().theme, "light");
    worker.close().await;
}

#[tokio::test]
async fn a_setting_that_does_not_work_or_is_not_saved_says_so() {
    let mut worker = TestWorker::new("settings-fail");
    worker.start().await;
    let saved = worker.saved_config();
    let notices = worker.change(SettingKey::ToolPack, "files,shel").await;
    assert_eq!(notices[0].level, NoticeLevel::Warning);
    assert!(worker.settings().problem.unwrap().contains("`shel`"));
    assert_eq!(worker.saved_config(), saved);

    // Without the workspace no runtime starts.
    let workspace = worker.dir.join("workspace");
    fs::remove_dir(&workspace).unwrap();
    let notices = worker.change(SettingKey::ExecutionMode, "plan").await;
    assert!(notices.iter().all(SeenNotice::is_error), "{notices:?}");
    assert!(worker.settings().problem.is_some());
    assert_eq!(worker.saved_config(), saved);
    assert_eq!(worker.state.mode(), ExecutionModeChoice::Normal);
    fs::create_dir(&workspace).unwrap();

    // The config is a folder now, so nothing can be written to it.
    let config = worker.dir.join("config.toml");
    fs::remove_file(&config).unwrap();
    fs::create_dir(&config).unwrap();
    let notices = worker.change(SettingKey::ExecutionMode, "plan").await;
    assert_eq!(notices.last().unwrap().level, NoticeLevel::Warning);
    let problem = worker.settings().problem.unwrap();
    assert!(problem.contains("only for now"), "{problem}");
    assert_eq!(worker.state.mode(), ExecutionModeChoice::Plan);
    worker.close().await;
}

#[tokio::test]
async fn a_reload_reads_the_config_and_keeps_the_session_the_goal_and_the_options() {
    let mut worker = TestWorker::new("reload");
    worker.start().await;
    worker.prompt("first question").await;
    worker.answer("/goal win", NoticeLevel::Success).await;
    worker.answer("/mode plan", NoticeLevel::Success).await;

    let mut config = worker.saved_config();
    config.approval_mode = ApprovalModeChoice::Yolo;
    config.default_provider = Some("openai".to_owned());
    config.theme = "amethyst".to_owned();
    let path = worker.dir.join("config.toml");
    config.save_to_path(&path).unwrap();
    worker.updates();
    let mut updates = Vec::new();
    let notices = worker.run_keeping("/reload", &mut updates).await;
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].level, NoticeLevel::Success);
    assert!(updates.iter().any(|update| matches!(
        update,
        InteractiveRuntimeUpdate::Appearance { theme_name: Some(name), .. } if name == "amethyst"
    )));
    assert_eq!(worker.settings().approval, ApprovalIndicator::Yolo);
    assert_eq!(worker.stack().provider_spec.model_id, "first");
    assert_eq!(worker.state.opts.goal_override.as_deref(), Some("win"));
    assert_eq!(worker.state.mode(), ExecutionModeChoice::Plan);
    assert_eq!(worker.stack().coordinator.transcript().len(), 2);

    // The rules in the config must not vanish together with the file.
    for broken in [Some("approval_mode = \"never\""), None] {
        match broken {
            Some(text) => fs::write(&path, text).unwrap(),
            None => fs::remove_file(&path).unwrap(),
        }
        let text = worker.answer("/reload", NoticeLevel::Error).await;
        assert!(text.contains("nothing has changed"), "{text}");
        assert_eq!(worker.settings().approval, ApprovalIndicator::Yolo);
    }
    worker.close().await;
}

#[tokio::test]
async fn an_effort_is_used_now_and_saved_only_on_request() {
    let mut worker = TestWorker::new("effort");
    worker.start().await;
    let text = worker.answer("/effort", NoticeLevel::Info).await;
    assert!(text.contains("▸ high"), "{text}");
    worker.run("/effort low").await;
    assert_eq!(worker.state.current_effort, ThinkingEffort::Low);
    assert_eq!(worker.saved_config().thinking_effort, "high");
    worker.run("/think max save").await;
    assert_eq!(worker.state.current_effort, ThinkingEffort::Max);
    assert_eq!(worker.saved_config().thinking_effort, "max");
    for command in ["/effort extreme", "/effort low now", "/effort low save x"] {
        worker.answer(command, NoticeLevel::Warning).await;
        assert_eq!(worker.state.current_effort, ThinkingEffort::Max);
    }
    worker.close().await;
}

/// `model:effort` wins over the effort in the config, also over a new one.
#[tokio::test]
async fn a_chosen_effort_wins_over_the_one_behind_the_name_of_the_model() {
    let mut worker = TestWorker::new("effort-suffix");
    let mut config = worker.saved_config();
    config.default_model = Some("ollama/first:max".to_owned());
    config.thinking_effort = "low".to_owned();
    config
        .save_to_path(&worker.dir.join("config.toml"))
        .unwrap();
    worker.state.cfg = config;
    worker.state.opts.model_override = Some("first:max".to_owned());
    worker.start().await;
    assert_eq!(worker.state.current_effort, ThinkingEffort::Max);

    // The config has this value already, but the model does not get it yet.
    for effort in ["low", "medium"] {
        let notices = worker.change(SettingKey::ThinkingEffort, effort).await;
        assert_eq!(worker.stack().provider_spec.thinking_effort, effort);
        assert_eq!(worker.saved_config().thinking_effort, effort);
        let levels: Vec<_> = notices.iter().map(|notice| notice.level).collect();
        assert_eq!(levels, [NoticeLevel::Success, NoticeLevel::Warning]);
        assert!(notices[1].message.contains("`max`"), "{notices:?}");
    }
    worker.close().await;
}

/// An answer to a command is no warning, and a card is one notice.
#[tokio::test]
async fn reports_answer_with_one_card() {
    let mut worker = TestWorker::new("reports");
    worker.start().await;
    worker.prompt("first question").await;
    worker.prompt("second question").await;
    for (command, expected) in [
        ("/model", "first"),
        ("/provider", "ollama"),
        ("/mode", "normal"),
        ("/goal", "no goal"),
        ("/tools", "no tools"),
        ("/memory", "Memory is off"),
        ("/doctor", "Verus kernels"),
        ("/status", "asks before a tool"),
        ("/session", "with 4 messages"),
        ("/tree", "#1 first question"),
        ("/security", "ssh_hosts"),
        ("/permissions", "denied_tools"),
        ("/context", "35 of"),
        ("/usage", "Turns         2,"),
        ("/stats", "60, 0 of them from the cache"),
        ("/compact", "below 80%"),
        ("/btw why?", ANSWER),
    ] {
        let text = worker.answer(command, NoticeLevel::Info).await;
        assert!(text.contains(expected), "{command}: {text}");
    }
    let text = worker.answer("/unknown", NoticeLevel::Warning).await;
    assert!(text.contains("`/unknown`"), "{text}");
    worker.close().await;
}

/// The list of hosts is a limit only if nobody sees which host a call wants.
#[tokio::test]
async fn the_security_report_says_what_is_reachable_with_and_without_questions() {
    let mut worker = TestWorker::new("security");
    worker.state.cfg.ssh_hosts = vec!["build.example.com".to_owned()];
    worker.state.cfg.restricted_paths = vec!["secrets".to_owned()];
    for (mode, auto_approve, expected) in [
        (
            ApprovalModeChoice::Default,
            false,
            "any host after you approve it",
        ),
        (
            ApprovalModeChoice::PromptAll,
            false,
            "any host after you approve it",
        ),
        (ApprovalModeChoice::Yolo, false, "only build.example.com"),
        (ApprovalModeChoice::Default, true, "only build.example.com"),
    ] {
        worker.state.cfg.approval_mode = mode;
        worker.state.opts.auto_approve = auto_approve;
        let text = worker.run("/security").await.remove(0).message;
        assert!(text.contains(expected), "{mode:?} {auto_approve}: {text}");
        assert!(text.contains(mode.as_str()), "{text}");
        assert!(text.contains("Always asks for   secrets"), "{text}");
        assert_eq!(
            text.contains("--auto-approve    on"),
            auto_approve,
            "{text}"
        );
    }
    worker.close().await;
}

#[tokio::test]
async fn a_session_is_exported_for_people_and_for_an_import() {
    let mut worker = TestWorker::new("export");
    worker.start().await;
    worker.answer("/export", NoticeLevel::Warning).await;
    worker.prompt("first question").await;
    let workspace = canonicalize(&worker.dir.join("workspace")).unwrap();

    let text = worker.answer("/export", NoticeLevel::Success).await;
    let path = workspace.join("oms-session-1.md");
    assert!(text.contains(path.to_str().unwrap()), "{text}");
    let document = fs::read_to_string(&path).unwrap();
    assert!(
        document.contains(&format!(
            "## User\n\nfirst question\n\n## Assistant\n\n{ANSWER}\n"
        )),
        "{document}"
    );

    worker
        .answer("/export out/talk.jsonl", NoticeLevel::Success)
        .await;
    let jsonl = fs::read_to_string(workspace.join("out/talk.jsonl")).unwrap();
    let other = SqliteSessionStore::open_in_memory().unwrap();
    let imported = other
        .import_jsonl_v4(&jsonl, EngineId::new(1), LeaseEpoch::initial())
        .unwrap();
    assert_eq!(imported.session_id.as_u64(), 1);

    for command in [
        "/export out/talk.jsonl",
        "/export ../outside.md",
        "/export talk.txt",
    ] {
        let notices = worker.run(command).await;
        assert_ne!(notices[0].level, NoticeLevel::Success, "{notices:?}");
    }
    assert_eq!(fs::read_dir(&workspace).unwrap().count(), 2);
    worker.close().await;
}

#[tokio::test]
async fn select_model_action_only_persists_when_switch_succeeds() {
    let mut worker = TestWorker::new("select-model-persist");
    let config_path = worker.dir.join("config.toml");
    worker.state.cfg.save_to_path(&config_path).unwrap();
    worker.state.config_path = Some(config_path.clone());
    worker.start().await;

    let before = fs::read_to_string(&config_path).unwrap();
    // Request a persistent switch to a provider without credentials (or not compiled in this
    // feature set) -> switch fails and must not write unapplied provider/model to config.toml.
    let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let outcome = super::actions::handle_tui_action(
        &mut worker.state,
        TuiAction::SelectModel {
            model_id: "gpt-5".to_owned(),
            provider: "azure".to_owned(),
            persistent: true,
        },
        &mut shutdown_rx,
    )
    .await;
    assert!(matches!(outcome, super::actions::ActionOutcome::Continue));
    let after_failure = fs::read_to_string(&config_path).unwrap();
    assert_eq!(
        before, after_failure,
        "failed SelectModel must not persist unapplied provider/model to config.toml"
    );

    // Request a persistent switch to a valid local Ollama model -> persists resolved provider/model.
    let outcome_ok = super::actions::handle_tui_action(
        &mut worker.state,
        TuiAction::SelectModel {
            model_id: "qwen2.5-coder:7b".to_owned(),
            provider: "ollama".to_owned(),
            persistent: true,
        },
        &mut shutdown_rx,
    )
    .await;
    assert!(matches!(
        outcome_ok,
        super::actions::ActionOutcome::Continue
    ));
    let reloaded = OmsNextConfig::load_from_path(&config_path).unwrap();
    assert_eq!(reloaded.default_provider.as_deref(), Some("ollama"));
    assert_eq!(reloaded.default_model.as_deref(), Some("qwen2.5-coder:7b"));

    worker.close().await;
}

#[tokio::test]
async fn modelpreset_use_clears_existing_overrides_and_routing() {
    let mut worker = TestWorker::new("preset-override-clear");
    worker.start().await;

    let endpoint = worker.state.opts.endpoint_override.clone().unwrap();
    worker.state.cfg.endpoint_override = Some(endpoint);
    worker
        .state
        .cfg
        .save_to_path(&worker.dir.join("config.toml"))
        .unwrap();

    worker.run("/modelpreset set fast ollama/second:low").await;
    // Prior model override and pinned routing are active from `worker.start()`.
    assert_eq!(worker.state.opts.model_override.as_deref(), Some("first"));

    let notices = worker.run("/modelpreset use fast").await;
    assert!(
        notices
            .iter()
            .any(|notice| notice.code == "PRESET" && notice.level == NoticeLevel::Success),
        "{notices:?}"
    );
    assert_eq!(worker.state.opts.model_override.as_deref(), Some("second"));
    assert_eq!(
        worker.state.opts.thinking_effort_override.as_deref(),
        Some("low")
    );
    assert_eq!(worker.state.current_effort, ThinkingEffort::Low);
    assert_eq!(worker.stack().provider_spec.model_id, "second");

    worker.close().await;
}

/// Without a stored turn there is nothing to repeat, but the prompt can still run.
#[tokio::test]
async fn a_retry_without_a_stored_turn_runs_the_last_prompt() {
    let mut worker = TestWorker::new("retry-fallback");
    worker.start().await;
    worker.state.last_user_prompt = Some("please retry this prompt".to_owned());

    let (outcome, _) = worker.run_outcome("/retry").await;
    assert!(matches!(outcome, super::actions::ActionOutcome::RetryTurn));
    let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
    assert!(!handle_turn(&mut worker.state, TurnInput::Retry, &mut shutdown_rx).await);
    let transcript = worker.stack().coordinator.transcript();
    assert_eq!(questions(transcript), ["please retry this prompt"]);
    worker.close().await;
}

/// The rules of a project hold only there, so the wizard must not write them into the file of the
/// user.
#[tokio::test]
async fn the_setup_changes_only_its_own_keys_in_the_config_of_the_user() {
    let mut worker = TestWorker::new("setup-project");
    let config_path = worker.dir.join("config.toml");
    let mut before = worker.saved_config();
    before.enabled_modules = vec!["frontend-tui".to_owned(), "provider-ollama".to_owned()];
    before.save_to_path(&config_path).unwrap();
    let workspace = worker.dir.join("workspace");
    fs::create_dir_all(workspace.join(".oms")).unwrap();
    fs::write(
        workspace.join(".oms/config.toml"),
        "approval_mode = \"prompt-all\"\nmode = \"plan\"\ndenied_tools = [\"shell\"]\nrestricted_paths = [\"private\"]\n",
    )
    .unwrap();
    worker.state.cfg = before.clone();
    worker.state.cfg.apply_project_config(&workspace).unwrap();
    assert_eq!(worker.state.cfg.denied_tools, ["shell"]);
    worker.start().await;

    let setup = SetupWizardResult {
        provider: "ollama".to_owned(),
        auth_method: SetupAuthMethod::LocalEndpoint,
        auth_env_var: "OLLAMA_API_KEY".to_owned(),
        model_id: "second".to_owned(),
        thinking_effort: ThinkingEffort::Low,
        tool_pack: "none".to_owned(),
        enabled_modules: vec!["mcp".to_owned()],
        theme_name: "light".to_owned(),
        symbol_preset: SymbolPreset::Ascii,
        keybinding_profile: KeybindingProfile::Vim,
        keybinding_scope_hint: KeybindingScope::Composer,
    };
    let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let action = TuiAction::CompleteSetup(setup);
    let outcome =
        super::actions::handle_tui_action(&mut worker.state, action, &mut shutdown_rx).await;
    assert!(matches!(outcome, super::actions::ActionOutcome::Continue));

    let mut expected = before;
    expected.default_provider = Some("ollama".to_owned());
    expected.default_model = Some("second".to_owned());
    expected.thinking_effort = "low".to_owned();
    expected.enabled_modules.push("tool-mcp-bridge".to_owned());
    expected.theme = "light".to_owned();
    expected.symbol_preset = Some("ascii".to_owned());
    expected.vim_mode = true;
    let text = |cfg: &OmsNextConfig| toml::to_string(cfg).unwrap();
    assert_eq!(text(&worker.saved_config()), text(&expected));

    // The rules of the project still hold, and the conversation stays with its model.
    assert_eq!(worker.state.cfg.denied_tools, ["shell"]);
    assert_eq!(worker.state.current_effort, ThinkingEffort::Low);
    assert_eq!(worker.stack().provider_spec.model_id, "first");
    worker.close().await;
}

/// The interface sends every command of its list, so none of them may be unknown here.
#[tokio::test]
async fn every_listed_command_is_known() {
    let mut worker = TestWorker::new("listed-commands");
    let names = BUILTIN_SLASH_COMMANDS
        .iter()
        .filter(|spec| spec.runtime_handled)
        .flat_map(SlashCommandSpec::names);
    for name in names {
        let (_, notices) = Box::pin(worker.run_outcome(name)).await;
        let is_unknown = |notice: &SeenNotice| notice.message.contains("There is no command");
        assert!(!notices.iter().any(is_unknown), "{name}: {notices:?}");
    }
    worker.close().await;
}

#[cfg(all(feature = "middleware-core", feature = "worktree"))]
#[tokio::test]
async fn notes_outlive_a_restart_and_the_lists_answer() {
    let mut worker = TestWorker::new("notes-restart");
    worker.start().await;
    for (command, level, part) in [
        ("/notes", NoticeLevel::Info, "No session notes"),
        (
            "/notes add keep the API",
            NoticeLevel::Success,
            "keep the API",
        ),
        ("/notes add", NoticeLevel::Warning, "Usage"),
        ("/restart", NoticeLevel::Success, "Restarted"),
        ("/notes", NoticeLevel::Info, "Notes (1)"),
        ("/notes clear", NoticeLevel::Success, "Cleared 1"),
        ("/forget-approvals", NoticeLevel::Info, "No remembered"),
        ("/ttsr", NoticeLevel::Info, "TTSR"),
        ("/worktree", NoticeLevel::Info, "No managed worktrees"),
    ] {
        let text = worker.answer(command, level).await;
        assert!(text.contains(part), "{command}: {text}");
    }
    worker.close().await;
}

#[cfg(feature = "middleware-core")]
#[tokio::test]
async fn a_shake_that_changes_nothing_is_no_success() {
    let mut worker = TestWorker::new("shake");
    worker.start().await;
    worker.prompt("first question").await;
    let text = worker.answer("/shake", NoticeLevel::Info).await;
    assert!(text.contains("Nothing had to change"), "{text}");
    worker.answer("/shake images", NoticeLevel::Warning).await;
    worker.close().await;
}
