//! [`RpcRuntimeHost`] trait implementation bridging [`LiveRpcHost`] to `oms-next` sessions.

use std::sync::{Arc, PoisonError, atomic::Ordering};

use async_trait::async_trait;
use oms_contracts::{BranchId, CompactionMode, LeaseEpoch, SessionId};
use oms_frontend_rpc::{
    AbortParams, AbortResult, AuthStatusParams, AuthStatusResult, CompactParams, CompactResult,
    ConfigGetParams, ConfigGetResult, ContextInspectParams, ContextInspectResult, EffortSetParams,
    EffortSetResult, FollowUpParams, FollowUpResult, ModeSetParams, ModeSetResult, ModelListParams,
    ModelListResult, ModelSetParams, ModelSetResult, NotesAddParams, NotesAddResult,
    NotesClearParams, NotesClearResult, NotesListParams, NotesListResult, NotesPinParams,
    NotesPinResult, NotesRemoveParams, NotesRemoveResult, PresetListParams, PresetListResult,
    PresetSetParams, PresetSetResult, PromptParams, PromptResult, RetryParams, RetryResult,
    RpcContext, RpcError, RpcRuntimeHost, SessionBranchParams, SessionBranchResult,
    SessionDeleteParams, SessionDeleteResult, SessionForkParams, SessionForkResult,
    SessionInfoParams, SessionInfoResult, SessionLabelParams, SessionLabelResult,
    SessionListParams, SessionListResult, SessionNewParams, SessionNewResult, SessionPinParams,
    SessionPinResult, SessionResumeParams, SessionResumeResult, SessionSummary, ShakeParams,
    ShakeResult, TodoClearParams, TodoClearResult, TodoListParams, TodoListResult, TodoSetParams,
    TodoSetResult, TodoUpdateParams, TodoUpdateResult,
};
use oms_runtime::{CompactionRequest, RuntimeError};
use oms_sdk::CancelSignal;
use oms_storage_sqlite::SqliteSessionStore;
use tokio::sync::oneshot;

use super::{
    CancelSlotGuard, LiveRpcHost, StreamingBehavior, close_rpc_session, current_run_and_turn,
    drain_queued_follow_ups, forward_rpc_events, run_live_rpc_turn,
};
use crate::runtime_stack::{allocate_next_session_id, scrub_with_redactor};

#[async_trait]
impl RpcRuntimeHost for LiveRpcHost {
    async fn prompt(
        &self,
        params: PromptParams,
        ctx: RpcContext,
    ) -> Result<PromptResult, RpcError> {
        let session = self.resolve_session(params.session_id, &ctx, true).await?;
        let sid = session.meta.session_id;

        let queued = session
            .meta
            .try_enqueue_streaming_prompt(params.streaming_behavior, &params.text)?;
        if queued.is_some() {
            let (run_id, turn_id) = current_run_and_turn(&session.meta);
            return Ok(PromptResult {
                session_id: sid,
                run_id,
                turn_id,
                finish_reason: None,
                queued: true,
            });
        }

        let summary = run_live_rpc_turn(&session, params.text, &ctx).await?;
        Ok(PromptResult {
            session_id: sid,
            run_id: summary.run_id,
            turn_id: summary.turn_id,
            finish_reason: Some(summary.finish_reason),
            queued: false,
        })
    }

    async fn follow_up(
        &self,
        params: FollowUpParams,
        ctx: RpcContext,
    ) -> Result<FollowUpResult, RpcError> {
        let session = self.resolve_session(params.session_id, &ctx, false).await?;
        let sid = session.meta.session_id;
        // Behind no turn it would wait until somebody sends another prompt.
        let queue_len = session
            .meta
            .try_enqueue_streaming_prompt(Some(StreamingBehavior::FollowUp), &params.text)?
            .ok_or_else(|| {
                RpcError::conflict(format!(
                    "session #{} runs no turn that something could follow; send a `prompt`",
                    sid.as_u64()
                ))
            })?;
        Ok(FollowUpResult {
            queued: true,
            session_id: sid,
            queue_len,
        })
    }

    async fn abort(&self, params: AbortParams, ctx: RpcContext) -> Result<AbortResult, RpcError> {
        let session = self.resolve_session(params.session_id, &ctx, false).await?;
        let aborted = session.meta.cancel_turn();
        Ok(AbortResult {
            aborted,
            session_id: session.meta.session_id,
        })
    }

    async fn retry(&self, params: RetryParams, ctx: RpcContext) -> Result<RetryResult, RpcError> {
        let session = self.resolve_session(params.session_id, &ctx, false).await?;
        let mut guard = session.stack.lock().await;
        let Some(stack) = guard.as_mut() else {
            return Err(RpcError::session_not_found("session is closed"));
        };
        let (cancel_tx, cancel_signal) = CancelSignal::channel();
        *session
            .meta
            .cancel_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(cancel_tx);
        let cancel_guard = CancelSlotGuard {
            meta: Arc::clone(&session.meta),
        };
        let (done_tx, done_rx) = oneshot::channel::<()>();
        let forwarder = tokio::spawn(forward_rpc_events(
            stack.coordinator.subscribe_events(),
            done_rx,
            ctx.clone(),
            stack.redactor.clone(),
        ));
        let summary = stack
            .coordinator
            .retry_last_turn_cancellable(cancel_signal)
            .await;
        session.meta.lease_epoch.store(
            stack.coordinator.writer_lease_epoch().as_u64(),
            Ordering::Release,
        );
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a closed receiver means the event forwarder already exited"
        )]
        let _ = done_tx.send(());
        #[expect(
            clippy::let_underscore_must_use,
            reason = "join errors on forwarder teardown do not override the retry outcome"
        )]
        let _ = forwarder.await;

        match summary {
            Ok(summary) => {
                let attempt = session.meta.retry_attempts.fetch_add(1, Ordering::AcqRel) + 1;
                session
                    .meta
                    .last_run_id
                    .store(summary.run_id.as_u64(), Ordering::Release);
                session
                    .meta
                    .last_turn_id
                    .store(summary.turn_id.as_u64(), Ordering::Release);
                let final_summary = drain_queued_follow_ups(&session, stack, &ctx, summary).await?;
                drop(cancel_guard);
                Ok(RetryResult {
                    session_id: session.meta.session_id,
                    run_id: final_summary.run_id,
                    turn_id: final_summary.turn_id,
                    attempt,
                })
            }
            Err(RuntimeError::Cancelled) => {
                drop(cancel_guard);
                Err(RpcError::cancelled("retry cancelled"))
            }
            Err(error) => {
                drop(cancel_guard);
                let clean = scrub_with_redactor(&stack.redactor, &error.to_string());
                Err(RpcError::internal(ctx.redact_str(&clean)))
            }
        }
    }

    async fn compact(
        &self,
        params: CompactParams,
        ctx: RpcContext,
    ) -> Result<CompactResult, RpcError> {
        let session = self.resolve_session(params.session_id, &ctx, false).await?;
        let strategy = params.strategy.unwrap_or(CompactionMode::Soft);
        let mut guard = session.stack.lock().await;
        let Some(stack) = guard.as_mut() else {
            return Err(RpcError::session_not_found("session is closed"));
        };
        let report = stack
            .coordinator
            .compact_session_with_options(CompactionRequest {
                context_limit_tokens: stack.provider_spec.context_window_tokens.max(1),
                mode: strategy,
                focus: params.custom_instructions,
                force_below_hysteresis: true,
            })
            .await
            .map_err(|error| {
                let clean = scrub_with_redactor(&stack.redactor, &error.to_string());
                RpcError::internal(ctx.redact_str(&format!("compaction failed: {clean}")))
            })?;
        Ok(CompactResult {
            session_id: session.meta.session_id,
            strategy,
            summary: report.summary_text.map(|text| {
                let clean = scrub_with_redactor(&stack.redactor, &text);
                ctx.redact_str(&clean)
            }),
            tokens_before: report.before_tokens,
            tokens_after: report.after_tokens,
        })
    }

    async fn shake(&self, params: ShakeParams, ctx: RpcContext) -> Result<ShakeResult, RpcError> {
        let session = self.resolve_session(params.session_id, &ctx, false).await?;
        let mut guard = session.stack.lock().await;
        let Some(stack) = guard.as_mut() else {
            return Err(RpcError::session_not_found("session is closed"));
        };
        let target = params
            .target_tokens
            .unwrap_or_else(|| stack.provider_spec.context_window_tokens.max(1));
        let report = stack
            .coordinator
            .compact_session_with_options(CompactionRequest {
                context_limit_tokens: target,
                mode: CompactionMode::Shake,
                focus: None,
                force_below_hysteresis: true,
            })
            .await
            .map_err(|error| {
                let clean = scrub_with_redactor(&stack.redactor, &error.to_string());
                RpcError::internal(ctx.redact_str(&format!("shake failed: {clean}")))
            })?;
        Ok(ShakeResult {
            session_id: session.meta.session_id,
            removed_entries: report.messages_before.saturating_sub(report.messages_after),
            tokens_before: report.before_tokens,
            tokens_after: report.after_tokens,
        })
    }

    async fn session_info(
        &self,
        params: SessionInfoParams,
        ctx: RpcContext,
    ) -> Result<SessionInfoResult, RpcError> {
        let session = self.resolve_session(params.session_id, &ctx, false).await?;
        let message_count =
            count_session_messages(&self.base_opts.data_dir, session.meta.session_id);
        let label = session
            .meta
            .label
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let model = session
            .meta
            .model
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let effort = *session
            .meta
            .effort
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let preset = session
            .meta
            .active_preset
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mode = *session
            .meta
            .mode
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let queued_follow_ups = session
            .meta
            .follow_ups
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        Ok(SessionInfoResult {
            session_id: session.meta.session_id,
            branch_id: BranchId::new(session.meta.branch_id.load(Ordering::Acquire)),
            lease_epoch: LeaseEpoch::new(session.meta.lease_epoch.load(Ordering::Acquire)),
            label,
            pinned: session.meta.pinned.load(Ordering::Acquire),
            model,
            effort,
            preset,
            mode,
            is_streaming: session.meta.is_streaming(),
            message_count,
            queued_follow_ups,
        })
    }

    async fn session_list(
        &self,
        params: SessionListParams,
        _ctx: RpcContext,
    ) -> Result<SessionListResult, RpcError> {
        let limit = params.limit.unwrap_or(50).clamp(1, 250);
        let mut out = Vec::new();
        let db_path = self.base_opts.data_dir.join("sessions.sqlite");
        if db_path.is_file() {
            let store = SqliteSessionStore::open(&db_path).map_err(|error| {
                RpcError::internal(format!("failed opening sessions.sqlite: {error}"))
            })?;
            let summaries = store
                .list_recent_sessions(limit)
                .map_err(|error| RpcError::internal(format!("failed listing sessions: {error}")))?;
            let open = self.sessions.lock().await;
            for summary in summaries {
                if params.pinned_only && !summary.pinned {
                    continue;
                }
                // The store does not say which model a session had.
                let model = open.get(&summary.header.session_id).map_or_else(
                    || "unknown".to_owned(),
                    |session| {
                        session
                            .meta
                            .model
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .clone()
                    },
                );
                out.push(SessionSummary {
                    session_id: summary.header.session_id,
                    branch_id: summary.header.active_branch_id,
                    label: summary.title,
                    pinned: summary.pinned,
                    model,
                    message_count: usize::try_from(summary.active_branch.message_count)
                        .unwrap_or(usize::MAX),
                    updated_at_unix_ms: summary.header.updated_at_unix_ms,
                });
            }
        }
        Ok(SessionListResult { sessions: out })
    }

    async fn session_new(
        &self,
        params: SessionNewParams,
        ctx: RpcContext,
    ) -> Result<SessionNewResult, RpcError> {
        let mut launch_opts = self.base_opts.clone();
        launch_opts.session_id = None;
        launch_opts.branch_id = None;
        launch_opts.require_existing_session = false;
        if let Some(model) = params
            .model
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            launch_opts.model_override = Some(model.to_owned());
        }
        let session = self
            .build_live_session(launch_opts, &ctx, params.label)
            .await?;
        let sid = session.meta.session_id;
        let branch_id = BranchId::new(session.meta.branch_id.load(Ordering::Acquire));
        let lease_epoch = LeaseEpoch::new(session.meta.lease_epoch.load(Ordering::Acquire));
        self.sessions.lock().await.insert(sid, session);
        *self.active_session.lock().await = Some(sid);
        Ok(SessionNewResult {
            session_id: sid,
            branch_id,
            lease_epoch,
        })
    }

    async fn session_resume(
        &self,
        params: SessionResumeParams,
        ctx: RpcContext,
    ) -> Result<SessionResumeResult, RpcError> {
        let _changing = self.change_lock.lock().await;
        let open = self.sessions.lock().await.get(&params.session_id).cloned();
        // An open session goes on with the model and the mode that the client set.
        let mut launch_opts = open.as_ref().map_or_else(
            || self.base_opts.clone(),
            |session| session.launch_opts.clone(),
        );
        launch_opts.session_id = Some(params.session_id.as_u64());
        launch_opts.branch_id = params.branch_id.map(BranchId::as_u64);
        launch_opts.require_existing_session = true;
        let session = if let Some(open) = &open {
            self.replace_session(open, launch_opts, &ctx).await?
        } else {
            let session = self.build_live_session(launch_opts, &ctx, None).await?;
            self.sessions
                .lock()
                .await
                .insert(session.meta.session_id, Arc::clone(&session));
            session
        };
        let sid = session.meta.session_id;
        let branch_id = BranchId::new(session.meta.branch_id.load(Ordering::Acquire));
        let lease_epoch = LeaseEpoch::new(session.meta.lease_epoch.load(Ordering::Acquire));
        *self.active_session.lock().await = Some(sid);
        let message_count = count_session_messages(&self.base_opts.data_dir, sid);
        Ok(SessionResumeResult {
            session_id: sid,
            branch_id,
            lease_epoch,
            message_count,
        })
    }

    async fn session_branch(
        &self,
        params: SessionBranchParams,
        ctx: RpcContext,
    ) -> Result<SessionBranchResult, RpcError> {
        let session = self.resolve_session(params.session_id, &ctx, false).await?;
        let parent_branch_id = BranchId::new(session.meta.branch_id.load(Ordering::Acquire));
        let mut guard = session.stack.lock().await;
        let Some(stack) = guard.as_mut() else {
            return Err(RpcError::session_not_found("session is closed"));
        };
        let new_branch = stack
            .coordinator
            .create_branch()
            .await
            .map_err(|error| RpcError::internal(format!("branch creation failed: {error}")))?;
        let lease_epoch = stack.coordinator.writer_lease_epoch();
        session
            .meta
            .branch_id
            .store(new_branch.as_u64(), Ordering::Release);
        session
            .meta
            .lease_epoch
            .store(lease_epoch.as_u64(), Ordering::Release);
        Ok(SessionBranchResult {
            session_id: session.meta.session_id,
            branch_id: new_branch,
            parent_branch_id,
            lease_epoch,
        })
    }

    async fn session_fork(
        &self,
        params: SessionForkParams,
        ctx: RpcContext,
    ) -> Result<SessionForkResult, RpcError> {
        let parent = self.resolve_session(params.session_id, &ctx, false).await?;
        let parent_sid = parent.meta.session_id;
        let from_branch = params
            .from_branch_id
            .unwrap_or_else(|| BranchId::new(parent.meta.branch_id.load(Ordering::Acquire)));

        let new_sid = {
            let _fork_guard = self.fork_lock.lock().await;
            let store =
                SqliteSessionStore::open(parent.launch_opts.data_dir.join("sessions.sqlite"))
                    .map_err(|error| {
                        RpcError::internal(format!("failed opening sessions.sqlite: {error}"))
                    })?;
            let candidate = allocate_next_session_id(&store).map_err(RpcError::internal)?;
            let fork = if parent.meta.is_streaming() {
                SqliteSessionStore::fork_session_during_turn
            } else {
                SqliteSessionStore::fork_session
            };
            fork(
                &store,
                parent_sid,
                from_branch,
                candidate,
                params.label.as_deref(),
            )
            .map_err(|error| RpcError::internal(format!("session fork failed: {error}")))?;
            candidate
        };

        let mut fork_opts = parent.launch_opts.clone();
        fork_opts.session_id = Some(new_sid.as_u64());
        fork_opts.branch_id = Some(BranchId::initial().as_u64());
        fork_opts.require_existing_session = true;
        let forked = self
            .build_live_session(fork_opts, &ctx, params.label)
            .await?;
        let branch_id = BranchId::new(forked.meta.branch_id.load(Ordering::Acquire));
        let lease_epoch = LeaseEpoch::new(forked.meta.lease_epoch.load(Ordering::Acquire));
        self.sessions.lock().await.insert(new_sid, forked);
        Ok(SessionForkResult {
            session_id: new_sid,
            parent_session_id: parent_sid,
            branch_id,
            lease_epoch,
        })
    }

    async fn session_delete(
        &self,
        params: SessionDeleteParams,
        _ctx: RpcContext,
    ) -> Result<SessionDeleteResult, RpcError> {
        let _changing = self.change_lock.lock().await;
        let removed = self.sessions.lock().await.remove(&params.session_id);
        if let Some(session) = removed {
            session.meta.cancel_turn();
            close_rpc_session(session).await;
        }
        {
            let mut active = self.active_session.lock().await;
            if *active == Some(params.session_id) {
                *active = None;
            }
        }
        let db_path = self.base_opts.data_dir.join("sessions.sqlite");
        if !db_path.is_file() {
            return Ok(SessionDeleteResult {
                session_id: params.session_id,
                deleted: false,
            });
        }
        let store = SqliteSessionStore::open(&db_path).map_err(|error| {
            RpcError::internal(format!("failed opening sessions.sqlite: {error}"))
        })?;
        let deleted = store.delete_session(&params.session_id).is_ok();
        Ok(SessionDeleteResult {
            session_id: params.session_id,
            deleted,
        })
    }

    async fn session_label(
        &self,
        params: SessionLabelParams,
        ctx: RpcContext,
    ) -> Result<SessionLabelResult, RpcError> {
        let session = self.resolve_session(params.session_id, &ctx, false).await?;
        if let Some(title) = params.label.as_deref() {
            let mut guard = session.stack.lock().await;
            if let Some(stack) = guard.as_mut() {
                stack
                    .coordinator
                    .set_title(title)
                    .await
                    .map_err(|error| RpcError::internal(format!("set_title failed: {error}")))?;
            }
        }
        session
            .meta
            .label
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone_from(&params.label);
        Ok(SessionLabelResult {
            session_id: session.meta.session_id,
            entry_id: params.entry_id,
            label: params.label,
        })
    }

    async fn session_pin(
        &self,
        params: SessionPinParams,
        ctx: RpcContext,
    ) -> Result<SessionPinResult, RpcError> {
        let session = self.resolve_session(params.session_id, &ctx, false).await?;
        let db_path = self.base_opts.data_dir.join("sessions.sqlite");
        if db_path.is_file() {
            let store = SqliteSessionStore::open(&db_path).map_err(|error| {
                RpcError::internal(format!("failed opening sessions.sqlite: {error}"))
            })?;
            store
                .set_session_pin(&session.meta.session_id, params.pinned)
                .map_err(|error| RpcError::internal(format!("set_session_pin failed: {error}")))?;
        }
        session.meta.pinned.store(params.pinned, Ordering::Release);
        Ok(SessionPinResult {
            session_id: session.meta.session_id,
            pinned: params.pinned,
        })
    }

    async fn model_list(
        &self,
        params: ModelListParams,
        _ctx: RpcContext,
    ) -> Result<ModelListResult, RpcError> {
        Ok(self.handle_model_list(&params))
    }

    async fn model_set(
        &self,
        params: ModelSetParams,
        ctx: RpcContext,
    ) -> Result<ModelSetResult, RpcError> {
        self.handle_model_set(params, ctx).await
    }

    async fn effort_set(
        &self,
        params: EffortSetParams,
        ctx: RpcContext,
    ) -> Result<EffortSetResult, RpcError> {
        self.handle_effort_set(params, ctx).await
    }

    async fn preset_list(
        &self,
        params: PresetListParams,
        ctx: RpcContext,
    ) -> Result<PresetListResult, RpcError> {
        self.handle_preset_list(params, ctx).await
    }

    async fn preset_set(
        &self,
        params: PresetSetParams,
        ctx: RpcContext,
    ) -> Result<PresetSetResult, RpcError> {
        self.handle_preset_set(params, ctx).await
    }

    async fn mode_set(
        &self,
        params: ModeSetParams,
        ctx: RpcContext,
    ) -> Result<ModeSetResult, RpcError> {
        self.handle_mode_set(params, ctx).await
    }

    async fn config_get(
        &self,
        params: ConfigGetParams,
        _ctx: RpcContext,
    ) -> Result<ConfigGetResult, RpcError> {
        Ok(self.handle_config_get(params))
    }

    async fn context_inspect(
        &self,
        params: ContextInspectParams,
        ctx: RpcContext,
    ) -> Result<ContextInspectResult, RpcError> {
        self.handle_context_inspect(params, ctx).await
    }

    async fn notes_list(
        &self,
        params: NotesListParams,
        ctx: RpcContext,
    ) -> Result<NotesListResult, RpcError> {
        self.handle_notes_list(params, ctx).await
    }

    async fn notes_add(
        &self,
        params: NotesAddParams,
        ctx: RpcContext,
    ) -> Result<NotesAddResult, RpcError> {
        self.handle_notes_add(params, ctx).await
    }

    async fn notes_remove(
        &self,
        params: NotesRemoveParams,
        ctx: RpcContext,
    ) -> Result<NotesRemoveResult, RpcError> {
        self.handle_notes_remove(params, ctx).await
    }

    async fn notes_clear(
        &self,
        params: NotesClearParams,
        ctx: RpcContext,
    ) -> Result<NotesClearResult, RpcError> {
        self.handle_notes_clear(params, ctx).await
    }

    async fn notes_pin(
        &self,
        params: NotesPinParams,
        ctx: RpcContext,
    ) -> Result<NotesPinResult, RpcError> {
        self.handle_notes_pin(params, ctx).await
    }

    async fn todo_list(
        &self,
        params: TodoListParams,
        ctx: RpcContext,
    ) -> Result<TodoListResult, RpcError> {
        self.handle_todo_list(params, ctx).await
    }

    async fn todo_set(
        &self,
        params: TodoSetParams,
        ctx: RpcContext,
    ) -> Result<TodoSetResult, RpcError> {
        self.handle_todo_set(params, ctx).await
    }

    async fn todo_update(
        &self,
        params: TodoUpdateParams,
        ctx: RpcContext,
    ) -> Result<TodoUpdateResult, RpcError> {
        self.handle_todo_update(params, ctx).await
    }

    async fn todo_clear(
        &self,
        params: TodoClearParams,
        ctx: RpcContext,
    ) -> Result<TodoClearResult, RpcError> {
        self.handle_todo_clear(params, ctx).await
    }

    async fn auth_status(
        &self,
        params: AuthStatusParams,
        _ctx: RpcContext,
    ) -> Result<AuthStatusResult, RpcError> {
        Ok(self.handle_auth_status(&params))
    }
}

pub(super) fn count_session_messages(data_dir: &std::path::Path, session_id: SessionId) -> usize {
    let db_path = data_dir.join("sessions.sqlite");
    if !db_path.is_file() {
        return 0;
    }
    let Ok(store) = SqliteSessionStore::open(&db_path) else {
        return 0;
    };
    store
        .load_session_summary(session_id)
        .ok()
        .flatten()
        .map_or(0, |summary| {
            usize::try_from(summary.active_branch.message_count).unwrap_or(usize::MAX)
        })
}
