//! Unit tests for `LiveAcpBackend` session lifecycle, steering, forking, and shutdown.

use std::{fs, net::TcpListener, path::Path, time::Instant};

use tokio::{task::JoinHandle, time::timeout};

use super::*;
use crate::{
    config::{MemoryBackendChoice, ObserverChoice, ToolPackPreset},
    mesh_options::MeshOptions,
    providers::Routing,
};

/// Options for sessions below `dir` whose provider is at `address`.
fn launch_options(dir: &Path, address: &str) -> RuntimeLaunchOptions {
    let workspace = dir.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    RuntimeLaunchOptions {
        workspace,
        data_dir: dir.join("data"),
        explicit_data_dir: true,
        session_id: None,
        branch_id: None,
        require_existing_session: false,
        provider_override: Some("ollama".to_owned()),
        model_override: Some("test-model".to_owned()),
        endpoint_override: Some(format!("http://{address}")),
        thinking_effort_override: None,
        routing: Routing::default(),
        tools_override: Some(ToolPackPreset::None),
        memory_override: Some(MemoryBackendChoice::Off),
        observer_override: Some(ObserverChoice::Observational),
        mode_override: None,
        goal_override: None,
        auto_approve: false,
        approval_mode_override: None,
        explicit_store_modules: Vec::new(),
        oms_agent_dir: None,
        context_home_dir: Some(dir.join("home")),
        mesh: MeshOptions::default(),
    }
}

fn hello(session_id: &str) -> PromptParams {
    PromptParams {
        session_id: session_id.to_owned(),
        prompt: Vec::new(),
        text: Some("hello".to_owned()),
    }
}

/// `memory forget` takes over the sessions of the project in the same way as a second program
/// that resumes one.
#[tokio::test]
async fn a_session_that_another_writer_took_over_is_recovered_by_loading_it() {
    let dir = std::env::temp_dir().join(format!("oms-next-acp-stale-{}", std::process::id()));
    // Nothing listens on this address, so a prompt that gets as far as the provider fails too.
    let mut opts = launch_options(&dir, "127.0.0.1:1");
    opts.observer_override = Some(ObserverChoice::Off);
    let backend = LiveAcpBackend::new(OmsNextConfig::default(), None, opts.clone());
    let other_program = LiveAcpBackend::new(OmsNextConfig::default(), None, opts);
    let session = backend
        .new_session(NewSessionParams {
            cwd: None,
            model: Some("other-model".to_owned()),
            mcp_servers: Vec::new(),
        })
        .await
        .unwrap();
    let load = || LoadSessionParams {
        session_id: session.session_id.clone(),
        branch_id: None,
        cwd: None,
    };
    let taken = other_program.load_session(load()).await.unwrap();
    assert!(taken.lease_epoch > session.lease_epoch);

    let prompt = async || {
        let (event_tx, _events) = mpsc::channel(256);
        let params = hello(&session.session_id);
        backend
            .prompt(params, event_tx)
            .await
            .unwrap_err()
            .to_string()
    };
    let error = prompt().await;
    assert!(error.contains("stale"), "{error}");

    // A recovery that fails loses neither the model nor the notes of the session.
    backend
        .steer(SteeringParams {
            session_id: session.session_id.clone(),
            run_id: None,
            text: "a note".to_owned(),
        })
        .await
        .unwrap();
    let failed = backend
        .load_session(LoadSessionParams {
            // The data directory may not be in the workspace.
            cwd: Some(dir.to_str().unwrap().to_owned()),
            ..load()
        })
        .await;
    assert!(failed.is_err());

    let recovered = backend.load_session(load()).await.unwrap();
    assert!(recovered.lease_epoch > taken.lease_epoch);
    let live = backend.lookup_session(&session.session_id).await.unwrap();
    let model = live
        .stack
        .lock()
        .await
        .as_ref()
        .unwrap()
        .provider_spec
        .model_id
        .clone();
    assert_eq!(model, "other-model");
    let note = live
        .meta
        .steering
        .lock()
        .unwrap()
        .claim_and_submit_next()
        .unwrap();
    assert_eq!(note.map(|(_, text)| text).as_deref(), Some("a note"));
    drop(live);
    let error = prompt().await;
    assert!(!error.contains("stale"), "{error}");

    // Loading a session that works changes nothing.
    let again = backend.load_session(load()).await.unwrap();
    assert_eq!(again.lease_epoch, recovered.lease_epoch);
    backend.shutdown_all().await;
    other_program.shutdown_all().await;
    fs::remove_dir_all(&dir).unwrap();
}

/// A provider that takes connections and never answers, and a backend with a new session.
async fn silent_session(name: &str) -> (PathBuf, TcpListener, Arc<LiveAcpBackend>, String) {
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let dir = std::env::temp_dir().join(format!("oms-next-acp-{name}-{}", std::process::id()));
    let mut opts = launch_options(&dir, &silent.local_addr().unwrap().to_string());
    opts.observer_override = Some(ObserverChoice::Off);
    let backend = Arc::new(LiveAcpBackend::new(OmsNextConfig::default(), None, opts));
    let session = backend.new_session(NewSessionParams::default()).await;
    (dir, silent, backend, session.unwrap().session_id)
}

/// Start a turn, and return it with its events once it runs.
async fn running_turn(
    backend: &Arc<LiveAcpBackend>,
    session_id: &str,
) -> (
    JoinHandle<Result<PromptResult, AcpError>>,
    mpsc::Receiver<EngineEvent>,
) {
    let (event_tx, mut events) = mpsc::channel(256);
    let (backend, params) = (Arc::clone(backend), hello(session_id));
    let turn = tokio::spawn(async move { backend.prompt(params, event_tx).await });
    events.recv().await.unwrap();
    (turn, events)
}

fn load_params(session_id: &str) -> LoadSessionParams {
    LoadSessionParams {
        session_id: session_id.to_owned(),
        branch_id: None,
        cwd: None,
    }
}

#[tokio::test]
async fn a_turn_is_cancelled_when_its_client_is_gone() {
    let (dir, _silent, backend, session_id) = silent_session("gone").await;
    let (turn, events) = running_turn(&backend, &session_id).await;
    drop(events);
    let ended = timeout(Duration::from_secs(20), turn).await.unwrap();
    assert_eq!(ended.unwrap().unwrap().stop_reason, "cancelled");
    backend.shutdown_all().await;
    fs::remove_dir_all(&dir).unwrap();
}

/// The request to the provider has no outcome yet, but its turn will record one.
#[tokio::test]
async fn a_session_is_forked_while_its_turn_runs() {
    let (dir, silent, backend, session_id) = silent_session("fork").await;
    let (turn, events) = running_turn(&backend, &session_id).await;
    let request = tokio::task::spawn_blocking(move || silent.accept());
    let _connection = request.await.unwrap().unwrap();
    let fork = backend
        .fork_session(ForkSessionParams {
            session_id: session_id.clone(),
            from_branch_id: None,
            label: None,
        })
        .await
        .unwrap();
    assert_eq!(fork.parent_session_id, session_id);

    drop(events);
    let ended = timeout(Duration::from_secs(20), turn).await.unwrap();
    assert_eq!(ended.unwrap().unwrap().stop_reason, "cancelled");
    backend.shutdown_all().await;
    fs::remove_dir_all(&dir).unwrap();
}

/// A dropped turn records nothing, like one whose last write has failed.
#[tokio::test]
async fn a_session_with_the_open_work_of_an_ended_turn_is_not_forked() {
    let (dir, silent, backend, session_id) = silent_session("fork-open").await;
    let (turn, _events) = running_turn(&backend, &session_id).await;
    let request = tokio::task::spawn_blocking(move || silent.accept());
    let _connection = request.await.unwrap().unwrap();
    turn.abort();
    assert!(turn.await.unwrap_err().is_cancelled());
    let fork = backend
        .fork_session(ForkSessionParams {
            session_id,
            from_branch_id: None,
            label: None,
        })
        .await;
    assert!(matches!(fork, Err(AcpError::InvalidParams(_))), "{fork:?}");
    backend.shutdown_all().await;
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_replaced_session_does_not_go_on_with_its_turn() {
    let (dir, _silent, backend, session_id) = silent_session("replaced").await;
    let steer = async |text: &str| {
        let params = SteeringParams {
            session_id: session_id.clone(),
            run_id: None,
            text: text.to_owned(),
        };
        backend.steer(params).await.unwrap();
    };
    steer("taken by the turn").await;
    let (turn, _events) = running_turn(&backend, &session_id).await;
    steer("for the next turn").await;
    let old = backend.lookup_session(&session_id).await.unwrap();
    old.meta.is_stale.store(true, Ordering::Release);
    drop(old);
    backend
        .load_session(load_params(&session_id))
        .await
        .unwrap();
    // The result says how the turn ended, which does not matter here.
    let ended = timeout(Duration::from_secs(20), turn).await.unwrap();
    assert!(ended.is_ok());

    // The note of the old turn must not block the notes of the new session.
    let (turn, events) = running_turn(&backend, &session_id).await;
    drop(events);
    let ended = timeout(Duration::from_secs(20), turn).await.unwrap();
    assert_eq!(ended.unwrap().unwrap().stop_reason, "cancelled");
    backend.shutdown_all().await;
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn loads_of_one_session_at_once_open_it_once() {
    let (dir, _silent, backend, session_id) = silent_session("loads").await;
    backend.shutdown_all().await;
    let load = || backend.load_session(load_params(&session_id));
    let (first, second) = tokio::join!(load(), load());
    assert_eq!(first.unwrap().lease_epoch, second.unwrap().lease_epoch);
    backend.shutdown_all().await;
    fs::remove_dir_all(&dir).unwrap();
}

/// The second change must not start from options that the first one is about to replace.
#[tokio::test]
async fn a_mode_and_a_model_that_are_set_at_once_both_stay() {
    let (dir, _silent, backend, session_id) = silent_session("changes").await;
    let set_mode = backend.set_session_mode(SetSessionModeParams {
        session_id: session_id.clone(),
        mode_id: "plan".to_owned(),
    });
    let set_model = backend.set_session_config_option(SetSessionConfigOptionParams {
        session_id: session_id.clone(),
        config_id: "model".to_owned(),
        value: oms_frontend_acp::AcpConfigValue::String("second-model".to_owned()),
    });
    let (mode, model) = tokio::join!(set_mode, set_model);
    mode.unwrap();
    model.unwrap();

    let live = backend.lookup_session(&session_id).await.unwrap();
    assert_eq!(
        live.launch_opts.mode_override,
        Some(crate::config::ExecutionModeChoice::Plan)
    );
    let model = live
        .stack
        .lock()
        .await
        .as_ref()
        .unwrap()
        .provider_spec
        .model_id
        .clone();
    assert_eq!(model, "second-model");
    drop(live);
    backend.shutdown_all().await;
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn stored_sessions_are_listed_with_their_folder() {
    let (dir, _silent, backend, session_id) = silent_session("list").await;
    let live = backend.lookup_session(&session_id).await.unwrap();
    let mut stack = live.stack.lock().await;
    let coordinator = &mut stack.as_mut().unwrap().coordinator;
    coordinator.set_title("stored").await.unwrap();
    drop(stack);
    drop(live);
    backend.shutdown_all().await;

    let list = async |cwd: Option<String>| {
        let params = ListSessionsParams {
            cwd,
            ..ListSessionsParams::default()
        };
        backend.list_sessions(params).await.unwrap().sessions
    };
    let workspace = dir.join("workspace").display().to_string();
    for filter in [Some(workspace.clone()), None] {
        let [session] = list(filter).await.try_into().unwrap();
        assert_eq!(session.session_id, session_id);
        assert_eq!(session.title.as_deref(), Some("stored"));
        assert_eq!(session.cwd.as_ref(), Some(&workspace));
    }
    let elsewhere = dir.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    let others = list(Some(elsewhere.display().to_string())).await;
    assert!(others.is_empty(), "{others:?}");
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_waits_for_recovered_session_background_storage_to_release_handles() {
    use tokio::sync::broadcast;

    for (label, memory_choice) in [
        ("off", MemoryBackendChoice::Off),
        ("local", MemoryBackendChoice::Local),
    ] {
        let dir = std::env::temp_dir().join(format!(
            "oms-next-acp-bg-storage-{label}-{}",
            std::process::id()
        ));
        fs::remove_dir_all(&dir).ok();
        let mut opts = launch_options(&dir, "127.0.0.1:1");
        opts.observer_override = Some(ObserverChoice::Off);
        opts.memory_override = Some(memory_choice);
        let backend = LiveAcpBackend::new(OmsNextConfig::default(), None, opts);

        let session_id = backend
            .new_session(NewSessionParams::default())
            .await
            .unwrap()
            .session_id;
        backend.shutdown_all().await;

        // Recovering a session spawns a background blocking `collect_session_blobs` task (and
        // a retention worker when memory is enabled) holding cloned SQLite handles alongside
        // the coordinator's event sender.
        for attempt in 0..8 {
            backend
                .load_session(load_params(&session_id))
                .await
                .unwrap();
            let mut events = {
                let live = backend.lookup_session(&session_id).await.unwrap();
                let guard = live.stack.lock().await;
                guard.as_ref().unwrap().coordinator.subscribe_events()
            };
            backend.shutdown_all().await;

            let closed = loop {
                match events.try_recv() {
                    Ok(_) | Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                    Err(broadcast::error::TryRecvError::Closed) => break true,
                    Err(broadcast::error::TryRecvError::Empty) => break false,
                }
            };
            assert!(
                closed,
                "background storage task still holds coordinator handles after shutdown ({label}, attempt {attempt})"
            );
        }

        fs::remove_dir_all(&dir).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sessions_that_start_at_once_get_different_ids() {
    let (dir, _silent, backend, session_id) = silent_session("ids").await;
    let mut starting = JoinSet::new();
    for _ in 0..4 {
        let backend = Arc::clone(&backend);
        starting.spawn(async move { backend.new_session(NewSessionParams::default()).await });
    }
    let mut ids = std::collections::BTreeSet::from([session_id]);
    while let Some(started) = starting.join_next().await {
        ids.insert(started.unwrap().unwrap().session_id);
    }
    assert_eq!(ids.len(), 5, "{ids:?}");
    backend.shutdown_all().await;
    fs::remove_dir_all(&dir).unwrap();
}

/// The key and the server of `OpenAI` are not those of a provider in the catalog.
#[cfg(feature = "provider-openai")]
#[tokio::test]
async fn a_model_of_the_client_stays_in_the_chosen_catalog() {
    let dir = std::env::temp_dir().join(format!("oms-next-acp-catalog-{}", std::process::id()));
    let mut opts = launch_options(&dir, "127.0.0.1:1");
    opts.provider_override = Some("oms-catalog".to_owned());
    opts.observer_override = Some(ObserverChoice::Off);
    opts.oms_agent_dir = Some(dir.clone());
    fs::write(
        dir.join("models.yml"),
        "providers:\n  own:\n    baseUrl: http://127.0.0.1:1/v1\n    apiKey: \"sk-own-0123456789\"\n    models:\n      - id: first\n      - id: second\n",
    )
    .unwrap();
    let backend = LiveAcpBackend::new(OmsNextConfig::default(), None, opts);
    let session = backend
        .new_session(NewSessionParams {
            model: Some("second:high".to_owned()),
            ..NewSessionParams::default()
        })
        .await
        .unwrap();
    let live = backend.lookup_session(&session.session_id).await.unwrap();
    let spec = live
        .stack
        .lock()
        .await
        .as_ref()
        .unwrap()
        .provider_spec
        .clone();
    assert!(spec.from_oms_catalog);
    assert_eq!(
        (spec.model_id.as_str(), spec.thinking_effort.as_str()),
        ("second", "high")
    );
    drop(live);
    backend.shutdown_all().await;
    fs::remove_dir_all(&dir).unwrap();
}

/// Ollama is in this build and needs no key, so it would take over.
#[cfg(feature = "provider-openai")]
#[tokio::test]
async fn a_loaded_or_forked_session_does_not_move_to_another_provider() {
    let dir = std::env::temp_dir().join(format!("oms-next-acp-pinned-{}", std::process::id()));
    let mut opts = launch_options(&dir, "127.0.0.1:1");
    opts.provider_override = None;
    opts.model_override = None;
    opts.endpoint_override = None;
    opts.observer_override = Some(ObserverChoice::Off);
    opts.oms_agent_dir = Some(dir.clone());
    let models = dir.join("models.yml");
    let own = "  own:\n    baseUrl: http://127.0.0.1:1/v1\n    apiKey: \"sk-own-0123456789\"\n    models:\n      - id: one\n";
    fs::write(&models, format!("providers:\n{own}")).unwrap();
    let backend = LiveAcpBackend::new(OmsNextConfig::default(), None, opts);
    let session = backend.new_session(NewSessionParams::default()).await;
    let session_id = session.unwrap().session_id;
    let fork = || ForkSessionParams {
        session_id: session_id.clone(),
        from_branch_id: None,
        label: None,
    };

    // Another provider is the first one now.
    let new = own.replace("own", "new");
    fs::write(&models, format!("providers:\n{new}{own}")).unwrap();
    let forked = backend.fork_session(fork()).await.unwrap();
    let live = backend.lookup_session(&forked.session_id).await.unwrap();
    let provider = live
        .stack
        .lock()
        .await
        .as_ref()
        .unwrap()
        .provider_spec
        .provider_id
        .clone();
    assert_eq!(provider, "own");
    drop(live);

    fs::remove_file(&models).unwrap();
    let live = backend.lookup_session(&session_id).await.unwrap();
    live.meta.is_stale.store(true, Ordering::Release);
    drop(live);
    let loaded = backend.load_session(load_params(&session_id)).await;
    let forked = backend.fork_session(fork()).await;
    for error in [loaded.unwrap_err(), forked.unwrap_err()] {
        let error = error.to_string();
        assert!(error.contains("`own/one`"), "{error}");
    }
    backend.shutdown_all().await;
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn waiting_notes_are_in_the_new_session_before_the_old_one_has_closed() {
    let (dir, _silent, backend, session_id) = silent_session("notes").await;
    let params = SteeringParams {
        session_id: session_id.clone(),
        run_id: None,
        text: "a note".to_owned(),
    };
    backend.steer(params).await.unwrap();
    let old = backend.lookup_session(&session_id).await.unwrap();
    old.meta.is_stale.store(true, Ordering::Release);

    // The old session cannot close as long as something uses its runtime.
    let in_use = old.stack.lock().await;
    let loading = tokio::spawn({
        let (backend, params) = (Arc::clone(&backend), load_params(&session_id));
        async move { backend.load_session(params).await }
    });
    let new = timeout(Duration::from_secs(20), async {
        loop {
            let session = backend.lookup_session(&session_id).await.unwrap();
            if !Arc::ptr_eq(&session, &old) {
                return session;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let note = new.meta.steering.lock().unwrap().claim_and_submit_next();
    let text = note.unwrap().map(|(_, text)| text);
    assert_eq!(text.as_deref(), Some("a note"));
    assert!(!loading.is_finished());

    drop(in_use);
    drop(old);
    loading.await.unwrap().unwrap();
    drop(new);
    backend.shutdown_all().await;
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_session_id_has_no_sign() {
    for raw in ["7", " sess-7 ", "session:7", "session-07"] {
        assert_eq!(parse_numeric_session_id(raw).unwrap(), 7, "{raw}");
    }
    for raw in ["+7", "sess-+7", "session:+7", "-7", "0", "sess-", ""] {
        let error = parse_numeric_session_id(raw);
        assert!(matches!(error, Err(AcpError::InvalidParams(_))), "{raw}");
    }
}

#[tokio::test]
async fn only_a_missing_session_is_reported_as_missing() {
    let (dir, _silent, backend, session_id) = silent_session("missing").await;
    backend.shutdown_all().await;

    let error = backend.load_session(load_params("sess-99")).await;
    assert!(matches!(error, Err(AcpError::SessionNotFound(_))));
    let error = backend
        .load_session(LoadSessionParams {
            cwd: Some(dir.join("not found").to_str().unwrap().to_owned()),
            ..load_params(&session_id)
        })
        .await;
    assert!(matches!(error, Err(AcpError::Io(_))), "{error:?}");
    let error = backend
        .load_session(LoadSessionParams {
            branch_id: Some(77),
            ..load_params(&session_id)
        })
        .await;
    assert!(
        matches!(error, Err(AcpError::InvalidParams(_))),
        "{error:?}"
    );
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn all_sessions_close_within_the_limit_of_one() {
    // Connections are taken by the system, and nobody ever answers.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = silent.local_addr().unwrap();
    let dir = std::env::temp_dir().join(format!("oms-next-acp-close-{}", std::process::id()));
    let cfg = OmsNextConfig {
        observer_ws_url: Some(format!("ws://{address}")),
        ..OmsNextConfig::default()
    };
    let opts = launch_options(&dir, &address.to_string());
    let backend = Arc::new(LiveAcpBackend::new(cfg, None, opts));

    let mut prompts = Vec::new();
    for _ in 0..3 {
        let session = backend
            .new_session(NewSessionParams {
                cwd: None,
                model: None,
                mcp_servers: Vec::new(),
            })
            .await
            .unwrap();
        let (event_tx, mut events) = mpsc::channel(256);
        let backend = Arc::clone(&backend);
        let prompt =
            tokio::spawn(async move { backend.prompt(hello(&session.session_id), event_tx).await });
        // The turn runs once its first event arrives.
        events.recv().await.unwrap();
        prompts.push((prompt, events));
    }

    let started = Instant::now();
    backend.shutdown_all().await;
    let elapsed = started.elapsed();
    assert!(elapsed < TURN_END_LIMIT + SESSION_SAVE_LIMIT, "{elapsed:?}");
    for (prompt, _events) in prompts {
        assert_eq!(prompt.await.unwrap().unwrap().stop_reason, "cancelled");
    }
    fs::remove_dir_all(&dir).unwrap();
}
