//! Starting the runtime, and replacing it when the session, the model or a setting changes.

use std::sync::Arc;

use oms_contracts::{BranchId, SessionId};
use oms_frontend_tui::{InteractiveRuntimeUpdate, ThinkingEffort};
use tokio::sync::watch;

use super::{
    TuiWorkerState,
    history::show_history,
    live_stack::{LiveStackHandle, launch_live_stack, teardown_live_stack},
    ui::Ui,
    usage::SessionUsage,
    wait_for_shutdown,
};
use crate::{config::OmsNextConfig, runtime_stack::RuntimeLaunchOptions};

/// The session of the next runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SessionTarget {
    /// The one that is open. Without one, a new session.
    Keep,
    New,
    Existing {
        session_id: SessionId,
        branch_id: BranchId,
    },
}

impl SessionTarget {
    /// Write the session into `opts`, which name the one that is open. The goal is part of a
    /// session, so another one starts without it.
    pub(super) fn select(self, opts: &mut RuntimeLaunchOptions) {
        match self {
            Self::Keep => {}
            Self::New => {
                opts.session_id = None;
                opts.branch_id = None;
                opts.require_existing_session = false;
                opts.goal_override = None;
            }
            Self::Existing {
                session_id,
                branch_id,
            } => {
                if opts.session_id != Some(session_id.as_u64()) {
                    opts.goal_override = None;
                }
                name_stored_session(opts, session_id, branch_id);
            }
        }
    }
}

/// Let `opts` name a session that is stored.
fn name_stored_session(
    opts: &mut RuntimeLaunchOptions,
    session_id: SessionId,
    branch_id: BranchId,
) {
    opts.session_id = Some(session_id.as_u64());
    opts.branch_id = Some(branch_id.as_u64());
    opts.require_existing_session = true;
}

/// What is different in the next runtime.
#[derive(Debug, Clone)]
pub(super) struct StackChange {
    pub(super) cfg: OmsNextConfig,
    pub(super) opts: RuntimeLaunchOptions,
    pub(super) session: SessionTarget,
    /// The effort that the user asked for, if the change is about it.
    pub(super) effort: Option<ThinkingEffort>,
}

impl StackChange {
    /// The runtime as it is now.
    pub(super) fn none(state: &TuiWorkerState) -> Self {
        Self {
            cfg: state.cfg.clone(),
            opts: state.opts.clone(),
            session: SessionTarget::Keep,
            effort: None,
        }
    }

    /// The same runtime with another session.
    pub(super) fn session(state: &TuiWorkerState, session: SessionTarget) -> Self {
        Self {
            session,
            ..Self::none(state)
        }
    }
}

/// What came of starting a runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum StackStart {
    /// The new runtime is in use.
    Running,
    /// The new runtime did not start, for this reason.
    Failed(String),
    /// The program is ending.
    ShuttingDown,
}

/// Start a runtime while none runs. If it does not start, `state` stays as it is.
pub(super) async fn start_stack(
    state: &mut TuiWorkerState,
    change: StackChange,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> StackStart {
    let StackChange {
        cfg,
        mut opts,
        session,
        effort,
    } = change;
    session.select(&mut opts);
    let launched = tokio::select! {
        biased;
        () = wait_for_shutdown(shutdown_rx) => return StackStart::ShuttingDown,
        launched = Box::pin(launch_live_stack(
            &cfg,
            &opts,
            Arc::clone(&state.approval_impl),
            state.ui.clone(),
            &state.mesh,
        )) => launched,
    };
    let live = match launched {
        Ok(live) => live,
        Err(reason) => return StackStart::Failed(reason),
    };

    state.current_effort = effort
        .or_else(|| ThinkingEffort::parse(&live.stack.provider_spec.thinking_effort))
        .unwrap_or(state.current_effort);
    // The runtime after this one opens the same session.
    name_stored_session(&mut opts, live.stack.session_id, live.stack.branch_id);
    // It also runs on the same model and server.
    opts.routing = live.stack.routing.clone();
    state.cfg = cfg;
    state.opts = opts;
    state.offline = false;
    state.offline_reason = None;
    show_runtime(&state.ui, &live, state.current_effort).await;
    let notices = live.stack.skipped_notices.clone();
    state.active = Some(live);

    if session != SessionTarget::Keep {
        show_opened_session(state).await;
    }
    // The user has seen the others when an earlier runtime started.
    let new_notices: Vec<&str> = notices
        .iter()
        .filter(|notice| !state.seen_notices.contains(notice))
        .map(String::as_str)
        .collect();
    if !new_notices.is_empty() {
        state.ui.warning("STARTUP", new_notices.join("\n")).await;
    }
    state.seen_notices = notices;
    StackStart::Running
}

/// Show the session that is open now in place of the one before, and count its usage from here on.
pub(super) async fn show_opened_session(state: &mut TuiWorkerState) {
    state.usage = SessionUsage::default();
    state.last_user_prompt = None;
    state.tree_labels.clear();
    show_history(state).await;
}

/// Close the runtime and start another one.
///
/// If the new one does not start, the user is told, and the previous one starts again. If that
/// fails too, its session is kept for the next runtime.
pub(super) async fn hot_swap_stack(
    state: &mut TuiWorkerState,
    change: StackChange,
    notice_code: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> StackStart {
    let previous = state
        .active
        .is_some()
        .then(|| (StackChange::none(state), state.current_effort));
    // Tools and observer of the old runtime end before those of the new one start.
    let losses = teardown_live_stack(state.active.take()).await;
    let started = start_stack(state, change, shutdown_rx).await;
    if let Some(losses) = losses {
        state.ui.warning("SHUTDOWN", losses).await;
    }

    let StackStart::Failed(reason) = &started else {
        return started;
    };
    state
        .ui
        .error(notice_code, format!("Switch failed: {reason}"))
        .await;
    if let Some((previous, effort)) = previous {
        let previous = StackChange {
            effort: Some(effort),
            ..previous
        };
        match Box::pin(start_stack(state, previous, shutdown_rx)).await {
            StackStart::Running => {
                state
                    .ui
                    .info(notice_code, "The previous runtime is running again.")
                    .await;
                return started;
            }
            StackStart::Failed(reason) => {
                state
                    .ui
                    .error(
                        notice_code,
                        format!("The previous runtime did not start again: {reason}"),
                    )
                    .await;
            }
            StackStart::ShuttingDown => return StackStart::ShuttingDown,
        }
    }
    state.offline_reason = Some(reason.clone());
    show_no_runtime(state).await;
    started
}

async fn show_runtime(ui: &Ui, live: &LiveStackHandle, effort: ThinkingEffort) {
    let spec = &live.stack.provider_spec;
    ui.send(InteractiveRuntimeUpdate::ChromeUpdate {
        model_label: Some(spec.display_name.clone()),
        thinking_effort: Some(effort),
        context_window_tokens: Some(spec.context_window_tokens.max(1)),
        status_label: Some(format!("Ready ({})", live.stack.mode.as_str())),
    })
    .await;
}

/// Show that no model runs, with the settings that the next runtime gets.
pub(super) async fn show_no_runtime(state: &TuiWorkerState) {
    let label = state.idle_label();
    state
        .ui
        .send(InteractiveRuntimeUpdate::ChromeUpdate {
            model_label: Some(label.to_owned()),
            thinking_effort: Some(state.current_effort),
            context_window_tokens: None,
            status_label: Some(format!("{label} ({})", state.mode().as_str())),
        })
        .await;
}

#[cfg(test)]
#[cfg(feature = "provider-ollama")]
mod tests {
    use std::fs;

    use super::super::test_worker::TestWorker;

    /// Write a catalog with the model `one` for each provider, whose server is at this port.
    #[cfg(feature = "provider-openai")]
    fn write_catalog(worker: &TestWorker, providers: &[(&str, u16)]) {
        let entries: Vec<String> = providers
            .iter()
            .map(|(name, port)| {
                format!(
                    "  {name}:\n    baseUrl: http://127.0.0.1:{port}/v1\n    apiKey: \"sk-{name}-0123456789\"\n    models:\n      - id: one\n"
                )
            })
            .collect();
        let models = format!("providers:\n{}", entries.concat());
        fs::write(worker.dir.join("models.yml"), models).unwrap();
    }

    /// Use this provider, model and endpoint in the options, also after `/reload`.
    #[cfg(feature = "provider-openai")]
    fn set_options(worker: &mut TestWorker, [provider, model, endpoint]: [Option<&str>; 3]) {
        for opts in [&mut worker.state.opts, &mut worker.state.launch.opts] {
            opts.provider_override = provider.map(str::to_owned);
            opts.model_override = model.map(str::to_owned);
            opts.endpoint_override = endpoint.map(str::to_owned);
        }
    }

    /// The provider in use, and the port of its server.
    #[cfg(feature = "provider-openai")]
    fn in_use(worker: &TestWorker) -> (String, u16) {
        let spec = &worker.stack().provider_spec;
        let url = url::Url::parse(&spec.endpoint_url).unwrap();
        (spec.provider_id.clone(), url.port().unwrap())
    }

    #[cfg(feature = "provider-openai")]
    #[tokio::test]
    async fn an_endpoint_stays_with_the_provider_of_the_catalog_that_it_was_given_for() {
        let mut worker = TestWorker::new("catalog-endpoint");
        write_catalog(&worker, &[("alpha", 1), ("beta", 2), ("openai", 3)]);
        let endpoint = "http://127.0.0.1:9/v1";
        let options = ["oms-catalog", "beta/one", endpoint].map(Some);
        set_options(&mut worker, options);
        worker.start().await;
        assert_eq!(in_use(&worker), ("beta".to_owned(), 9));
        for (command, provider, port) in [
            // Another provider has this model too, and comes first.
            ("/model one", "beta", 9),
            ("/model alpha/one", "alpha", 1),
            ("/mode plan", "alpha", 1),
            ("/reload", "alpha", 1),
            // The catalog in use has a provider with this name.
            ("/model openai/one", "openai", 3),
            ("/model oms-catalog/beta/one", "beta", 9),
        ] {
            worker.run(command).await;
            assert_eq!(in_use(&worker), (provider.to_owned(), port), "{command}");
            assert!(worker.stack().provider_spec.from_oms_catalog, "{command}");
        }
        worker.close().await;
    }

    #[cfg(feature = "provider-openai")]
    #[tokio::test]
    async fn the_configured_endpoint_is_still_used_after_another_provider() {
        for is_running in [true, false] {
            let mut worker = TestWorker::new("configured-endpoint");
            write_catalog(&worker, &[("own", 1)]);
            let proxy = worker.state.opts.endpoint_override.take().unwrap();
            set_options(&mut worker, [None; 3]);
            worker.state.cfg.default_provider = Some("ollama".to_owned());
            worker.state.cfg.default_model = Some("first".to_owned());
            worker.state.cfg.endpoint_override = Some(proxy.clone());
            if is_running {
                worker.start().await;
                worker.run("/provider oms-catalog").await;
                assert_eq!(in_use(&worker), ("own".to_owned(), 1));
            }
            worker.run("/provider ollama").await;
            let spec = &worker.stack().provider_spec;
            assert!(spec.endpoint_url.starts_with(&proxy), "{spec:?}");
            assert_eq!(spec.model_id, "first");
            worker.close().await;
        }
    }

    /// Ollama is in this build and needs no key, so it would take over.
    #[cfg(feature = "provider-openai")]
    #[tokio::test]
    async fn a_changed_catalog_does_not_move_the_session() {
        let mut worker = TestWorker::new("changed-catalog");
        set_options(&mut worker, [None; 3]);
        write_catalog(&worker, &[("own", 1)]);
        worker.start().await;
        let own = ("own".to_owned(), 1);
        assert_eq!(in_use(&worker), own);

        write_catalog(&worker, &[("new", 2), ("own", 1)]);
        worker.run("/mode plan").await;
        assert_eq!(in_use(&worker), own);

        // The same provider with another server.
        write_catalog(&worker, &[("own", 2)]);
        let notices = worker.run("/mode normal").await;
        assert!(worker.state.active.is_none());
        assert!(notices[0].message.contains("`own/one`"), "{notices:?}");
        worker.run("/model one").await;
        assert_eq!(in_use(&worker), ("own".to_owned(), 2));

        fs::remove_file(worker.dir.join("models.yml")).unwrap();
        let notices = worker.run("/mode plan").await;
        assert!(worker.state.active.is_none());
        assert!(notices[0].message.contains("`own/one`"), "{notices:?}");
        worker.close().await;
    }

    /// `OpenAI` runs on the same module as the catalog, but must not get its prompts.
    #[cfg(feature = "provider-openai")]
    #[tokio::test]
    async fn a_switch_to_the_catalog_does_not_lead_to_another_provider() {
        let mut worker = TestWorker::new("catalog");
        fs::write(
            worker.dir.join("models.yml"),
            "providers:\n  own:\n    baseUrl: http://127.0.0.1:1/v1\n    apiKey: \"sk-own-0123456789\"\n    models:\n      - id: one\n      - id: two\n",
        )
        .unwrap();
        worker.start().await;
        // The last model does not exist, so the one before stays.
        for (command, model) in [
            ("/provider oms-catalog", "one"),
            ("/model two", "two"),
            ("/model oms-catalog/one", "one"),
            ("/model typo", "one"),
        ] {
            worker.run(command).await;
            let spec = &worker.stack().provider_spec;
            assert!(spec.from_oms_catalog, "{command}");
            assert_eq!(spec.model_id, model, "{command}");
        }
        worker.close().await;
    }

    #[tokio::test]
    async fn a_failed_switch_keeps_the_session_and_the_goal_in_use() {
        let mut worker = TestWorker::new("switch");
        worker.start().await;
        let session_id = worker.stack().session_id;

        // Without the workspace neither the new nor the old runtime starts.
        let workspace = worker.dir.join("workspace");
        fs::remove_dir(&workspace).unwrap();
        let notices = worker.run("/goal win").await;
        assert!(worker.state.active.is_none());
        assert_eq!(worker.state.opts.goal_override, None);
        assert_eq!(notices.len(), 2, "{notices:?}");
        for notice in &notices {
            assert!(notice.is_error(), "{notice:?}");
        }

        fs::create_dir(&workspace).unwrap();
        worker.run("/model second").await;
        assert_eq!(worker.stack().session_id, session_id);
        assert_eq!(worker.stack().provider_spec.model_id, "second");
        worker.close().await;
    }

    #[tokio::test]
    async fn changing_sessions_clears_the_previous_session_goal() {
        let mut worker = TestWorker::new("session-goal");
        worker.start().await;
        worker
            .answer("/goal win", oms_frontend_tui::NoticeLevel::Success)
            .await;
        assert_eq!(worker.state.opts.goal_override.as_deref(), Some("win"));
        worker.prompt("use this session").await;
        worker.run("/new").await;
        assert_eq!(worker.state.opts.goal_override, None);
        worker.close().await;
    }
}
