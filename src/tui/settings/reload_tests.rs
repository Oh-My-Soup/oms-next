//! What `/reload` takes from the config file, and what it leaves alone.

use std::fs;

use oms_frontend_tui::{NoticeLevel, SettingKey};

use crate::{
    config::{ApprovalModeChoice, ExecutionModeChoice, OmsNextConfig},
    tui::test_worker::TestWorker,
};

/// The user chose a model of the provider in the config. The file then names another provider, which
/// must not get the conversation.
#[tokio::test]
async fn a_reload_keeps_the_model_and_the_mode_of_this_run_and_names_them() {
    let mut worker = TestWorker::new("reload-choices");
    let server = worker.state.opts.endpoint_override.clone();
    for opts in [&mut worker.state.opts, &mut worker.state.launch.opts] {
        opts.provider_override = None;
        opts.model_override = None;
        opts.endpoint_override = None;
    }
    worker.state.cfg.default_provider = Some("ollama".to_owned());
    worker.state.cfg.endpoint_override = server;
    worker.start().await;
    worker.run("/model second").await;
    worker.answer("/mode plan", NoticeLevel::Success).await;
    let endpoint = worker.stack().provider_spec.endpoint_url.clone();

    let config = OmsNextConfig {
        default_provider: Some("openai".to_owned()),
        endpoint_override: Some("http://127.0.0.1:1".to_owned()),
        denied_tools: vec!["ssh".to_owned()],
        ..worker.saved_config()
    };
    config
        .save_to_path(&worker.dir.join("config.toml"))
        .unwrap();
    // The second time, the choices of the first one are still there.
    for _ in 0..2 {
        let text = worker.answer("/reload", NoticeLevel::Success).await;
        assert!(text.contains("ollama/second"), "{text}");
        assert!(text.contains("effort is high"), "{text}");
        assert!(text.contains("except for the provider"), "{text}");
        assert!(text.contains("mode is plan"), "{text}");
        let spec = &worker.stack().provider_spec;
        assert_eq!(spec.provider_id, "ollama");
        assert_eq!(spec.model_id, "second");
        assert_eq!(spec.endpoint_url, endpoint);
        assert_eq!(worker.state.mode(), ExecutionModeChoice::Plan);
        assert_eq!(worker.state.cfg.denied_tools, ["ssh"]);
    }
    // The config no longer names this server, but the next model of the provider stays on it.
    worker.answer("/model first", NoticeLevel::Success).await;
    let spec = &worker.stack().provider_spec;
    assert_eq!(spec.model_id, "first");
    assert_eq!(spec.endpoint_url, endpoint);
    worker.close().await;
}

/// The user was told that these hold for now, so another reason to read the file does not end them.
#[tokio::test]
async fn a_reload_keeps_changes_that_could_not_be_saved() {
    let mut worker = TestWorker::new("reload-unsaved");
    // Both come from the command line.
    for opts in [&mut worker.state.opts, &mut worker.state.launch.opts] {
        opts.mode_override = Some(ExecutionModeChoice::Normal);
        opts.approval_mode_override = Some(ApprovalModeChoice::Yolo);
    }
    worker.start().await;
    let path = worker.dir.join("config.toml");
    let text = fs::read_to_string(&path).unwrap();
    // Nothing can be written to a folder.
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    for (key, value) in [
        (SettingKey::ExecutionMode, "plan"),
        (SettingKey::ApprovalMode, "prompt-all"),
    ] {
        let notices = worker.change(key, value).await;
        let last = notices.last().unwrap();
        assert!(last.message.contains("only for now"), "{notices:?}");
    }
    fs::remove_dir(&path).unwrap();
    fs::write(&path, text).unwrap();

    let in_use = |worker: &TestWorker| {
        let state = &worker.state;
        (state.mode(), state.opts.approval_mode(&state.cfg))
    };
    worker.answer("/reload", NoticeLevel::Success).await;
    let kept = (ExecutionModeChoice::Plan, ApprovalModeChoice::PromptAll);
    assert_eq!(in_use(&worker), kept);

    // Once a value is saved, the file counts again.
    worker.change(SettingKey::ExecutionMode, "explore").await;
    let config = OmsNextConfig {
        mode: ExecutionModeChoice::Normal,
        ..worker.saved_config()
    };
    config.save_to_path(&path).unwrap();
    worker.answer("/reload", NoticeLevel::Success).await;
    let kept = (ExecutionModeChoice::Normal, ApprovalModeChoice::PromptAll);
    assert_eq!(in_use(&worker), kept);
    worker.close().await;
}

/// The agent can write a file in the workspace, so such a file cannot turn off the questions.
#[tokio::test]
async fn a_reload_ignores_yolo_from_a_config_in_the_workspace() {
    let mut worker = TestWorker::new("reload-yolo");
    let path = worker.dir.join("workspace/config.toml");
    let config = OmsNextConfig {
        approval_mode: ApprovalModeChoice::Yolo,
        ..worker.saved_config()
    };
    config.save_to_path(&path).unwrap();
    worker.state.config_path = Some(path);
    worker.start().await;

    let notices = worker.run("/reload").await;
    assert_eq!(notices.len(), 2, "{notices:?}");
    assert_eq!(notices[1].level, NoticeLevel::Warning);
    assert_eq!(notices[1].code, "APPROVAL");
    assert!(notices[1].message.contains("ignored"), "{notices:?}");
    let used = worker.state.opts.approval_mode(&worker.state.cfg);
    assert_eq!(used, ApprovalModeChoice::Default);
    worker.close().await;
}
