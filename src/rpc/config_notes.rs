//! Model selection, configuration, context inspection, session notes, todos, and auth status
//! handlers for [`LiveRpcHost`].

use std::{
    collections::BTreeMap,
    sync::PoisonError,
    time::{SystemTime, UNIX_EPOCH},
};

use oms_contracts::{
    EffortPolicy, ModelPreset, ModelPresetName, ModelRole, SessionNote, ThinkingEffort,
};
use oms_frontend_rpc::{
    AuthStatusParams, AuthStatusResult, ConfigGetParams, ConfigGetResult, ContextInspectParams,
    ContextInspectResult, ContextSectionUsage, EffortSetParams, EffortSetResult, ModeSetParams,
    ModeSetResult, ModelListParams, ModelListResult, ModelSetParams, ModelSetResult,
    NotesAddParams, NotesAddResult, NotesClearParams, NotesClearResult, NotesListParams,
    NotesListResult, NotesPinParams, NotesPinResult, NotesRemoveParams, NotesRemoveResult,
    PresetListParams, PresetListResult, PresetSetParams, PresetSetResult, ProviderId,
    RpcAuthProviderStatus, RpcContext, RpcError, RpcModelInfo, TodoClearParams, TodoClearResult,
    TodoListParams, TodoListResult, TodoSetParams, TodoSetResult, TodoUpdateParams,
    TodoUpdateResult,
};
use serde_json::{Value, json};

use super::{LiveRpcHost, choice_from_rpc_mode, handlers::count_session_messages};
use crate::{
    providers::{
        ProviderKind, choose_model_of, context_window, discover_provider_statuses_in,
        parse_model_target_for_provider,
    },
    runtime_stack::scrub_with_redactor,
};

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|dur| u64::try_from(dur.as_millis()).ok())
        .unwrap_or(0)
}

impl LiveRpcHost {
    pub(super) fn handle_model_list(&self, params: &ModelListParams) -> ModelListResult {
        // The model of the config is one of its provider only.
        let named = self
            .cfg
            .default_provider
            .as_deref()
            .and_then(ProviderKind::parse);
        let configured = self.cfg.default_model.as_deref().and_then(|model| {
            let (kind, model, _) = parse_model_target_for_provider(model, named);
            Some((kind?, model))
        });
        let mut models = Vec::new();
        for kind in ProviderKind::ALL {
            if !kind.is_compiled() {
                continue;
            }
            if let Some(filter) = &params.provider {
                if filter.as_str() != kind.as_str() {
                    continue;
                }
            }
            let Ok(provider_id) = ProviderId::new(kind.as_str()) else {
                continue;
            };
            let model_id = match &configured {
                Some((provider, model)) if *provider == kind => model.clone(),
                _ => kind.default_model().to_owned(),
            };
            if let Some(query) = params.query.as_deref() {
                let needle = query.to_ascii_lowercase();
                if !model_id.to_ascii_lowercase().contains(&needle)
                    && !kind.as_str().contains(&needle)
                {
                    continue;
                }
            }
            models.push(RpcModelInfo {
                provider: provider_id,
                display_name: format!("{}/{}", kind.as_str(), model_id),
                context_window: context_window(kind, &model_id),
                model_id,
                supported_efforts: ThinkingEffort::ALL.to_vec(),
                default_service_tier: oms_contracts::ServiceTier::Default,
            });
        }
        if let Some(limit) = params.limit {
            models.truncate(limit);
        }
        ModelListResult { models }
    }

    pub(super) async fn handle_model_set(
        &self,
        params: ModelSetParams,
        ctx: RpcContext,
    ) -> Result<ModelSetResult, RpcError> {
        let role = params.role.unwrap_or(ModelRole::Default);
        if role != ModelRole::Default {
            return Err(RpcError::invalid_params(
                "only the model with the role `default` can be set",
            ));
        }
        let rebuilt = self
            .rebuild_session(params.session_id, &ctx, |cfg, opts| {
                let provider = params.provider.as_ref().map(ProviderId::as_str);
                choose_model_of(cfg, opts, provider, &params.model_id)
                    .map(drop)
                    .map_err(RpcError::invalid_params)
            })
            .await?;
        rebuilt.meta.set_preset(None);
        let model_id = rebuilt
            .meta
            .model
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Ok(ModelSetResult {
            session_id: rebuilt.meta.session_id,
            provider: params.provider,
            model_id,
            role,
        })
    }

    pub(super) async fn handle_effort_set(
        &self,
        params: EffortSetParams,
        ctx: RpcContext,
    ) -> Result<EffortSetResult, RpcError> {
        let rebuilt = self
            .rebuild_session(params.session_id, &ctx, |_, opts| {
                opts.thinking_effort_override = match params.policy {
                    EffortPolicy::Persistent(effort) => Some(effort.as_str().to_owned()),
                    EffortPolicy::Auto | EffortPolicy::Inherit => None,
                };
                Ok(())
            })
            .await?;
        rebuilt.meta.set_preset(None);
        let effort = *rebuilt
            .meta
            .effort
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Ok(EffortSetResult {
            session_id: rebuilt.meta.session_id,
            policy: params.policy,
            effective_effort: match effort {
                EffortPolicy::Persistent(effort) => Some(effort),
                EffortPolicy::Auto | EffortPolicy::Inherit => None,
            },
        })
    }

    pub(super) async fn handle_preset_list(
        &self,
        params: PresetListParams,
        ctx: RpcContext,
    ) -> Result<PresetListResult, RpcError> {
        let active_preset = match self.resolve_session(params.session_id, &ctx, false).await {
            Ok(session) => session
                .meta
                .active_preset
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            Err(_) => None,
        };
        let presets = self
            .cfg
            .model_presets
            .iter()
            .filter_map(|(name, preset)| {
                let preset_name = ModelPresetName::new(name).ok()?;
                let effort = preset
                    .effort
                    .as_deref()
                    .and_then(|raw| raw.parse::<ThinkingEffort>().ok())
                    .map_or(EffortPolicy::Auto, EffortPolicy::Persistent);
                Some(ModelPreset {
                    name: preset_name,
                    model: preset.selector_display(),
                    effort,
                    service_tier: oms_contracts::ServiceTier::Default,
                    cache_retention: oms_contracts::CacheRetention::default(),
                })
            })
            .collect();
        Ok(PresetListResult {
            presets,
            active_preset,
        })
    }

    pub(super) async fn handle_preset_set(
        &self,
        params: PresetSetParams,
        ctx: RpcContext,
    ) -> Result<PresetSetResult, RpcError> {
        let key = params.preset.as_str().to_ascii_lowercase();
        let stored = self.cfg.model_presets.get(&key).ok_or_else(|| {
            RpcError::not_found(format!("unknown model preset `{}`", params.preset.as_str()))
        })?;
        let effort = stored
            .effort
            .as_deref()
            .and_then(|raw| raw.parse::<ThinkingEffort>().ok())
            .map_or(EffortPolicy::Auto, EffortPolicy::Persistent);
        let rebuilt = self
            .rebuild_session(params.session_id, &ctx, |cfg, opts| {
                choose_model_of(cfg, opts, stored.provider.as_deref(), &stored.model)
                    .map_err(RpcError::invalid_params)?;
                opts.thinking_effort_override.clone_from(&stored.effort);
                Ok(())
            })
            .await?;
        rebuilt.meta.set_preset(Some(params.preset.clone()));
        Ok(PresetSetResult {
            session_id: rebuilt.meta.session_id,
            preset: ModelPreset {
                name: params.preset,
                model: stored.selector_display(),
                effort,
                service_tier: oms_contracts::ServiceTier::Default,
                cache_retention: oms_contracts::CacheRetention::default(),
            },
        })
    }

    pub(super) async fn handle_mode_set(
        &self,
        params: ModeSetParams,
        ctx: RpcContext,
    ) -> Result<ModeSetResult, RpcError> {
        let choice = choice_from_rpc_mode(params.mode)?;
        let rebuilt = self
            .rebuild_session(params.session_id, &ctx, |_, opts| {
                opts.mode_override = Some(choice);
                Ok(())
            })
            .await?;
        Ok(ModeSetResult {
            session_id: rebuilt.meta.session_id,
            mode: params.mode,
        })
    }

    pub(super) fn handle_config_get(&self, params: ConfigGetParams) -> ConfigGetResult {
        let mut entries = BTreeMap::new();
        entries.insert("tools".to_owned(), json!(self.cfg.tools));
        entries.insert("mode".to_owned(), json!(self.cfg.mode.as_str()));
        entries.insert(
            "approval_mode".to_owned(),
            json!(self.cfg.approval_mode.as_str()),
        );
        entries.insert(
            "thinking_effort".to_owned(),
            json!(self.cfg.thinking_effort),
        );
        entries.insert("memory".to_owned(), json!(self.cfg.memory.as_str()));
        entries.insert("observer".to_owned(), json!(self.cfg.observer.as_str()));
        if let Some(provider) = &self.cfg.default_provider {
            entries.insert("default_provider".to_owned(), json!(provider));
        }
        if let Some(model) = &self.cfg.default_model {
            entries.insert("default_model".to_owned(), json!(model));
        }
        if let Some(key) = params.key {
            let filtered: BTreeMap<String, Value> =
                entries.remove_entry(&key).into_iter().collect();
            return ConfigGetResult { entries: filtered };
        }
        ConfigGetResult { entries }
    }

    pub(super) async fn handle_context_inspect(
        &self,
        params: ContextInspectParams,
        ctx: RpcContext,
    ) -> Result<ContextInspectResult, RpcError> {
        let session = self.resolve_session(params.session_id, &ctx, false).await?;
        let message_count =
            count_session_messages(&self.base_opts.data_dir, session.meta.session_id);
        let guard = session.stack.lock().await;
        let Some(stack) = guard.as_ref() else {
            return Err(RpcError::session_not_found("session is closed"));
        };
        let note_count = stack
            .coordinator
            .list_session_notes()
            .map_or(0, |notes| notes.len());
        let active_host_tools = ctx.registered_host_tools().len();
        let active_uri_schemes = ctx.registered_uri_schemes().len();
        let estimated_tokens = stack.coordinator.estimated_history_tokens();
        Ok(ContextInspectResult {
            session_id: session.meta.session_id,
            estimated_tokens,
            context_window: stack.provider_spec.context_window_tokens,
            message_count,
            note_count,
            active_host_tools,
            active_uri_schemes,
            sections: vec![ContextSectionUsage {
                section: "messages".to_owned(),
                estimated_tokens,
                item_count: message_count,
            }],
        })
    }

    pub(super) async fn handle_notes_list(
        &self,
        params: NotesListParams,
        ctx: RpcContext,
    ) -> Result<NotesListResult, RpcError> {
        let session = self.resolve_session(params.session_id, &ctx, false).await?;
        let guard = session.stack.lock().await;
        let Some(stack) = guard.as_ref() else {
            return Err(RpcError::session_not_found("session is closed"));
        };
        let mut notes = stack.coordinator.list_session_notes().map_err(|error| {
            let clean = scrub_with_redactor(&stack.redactor, &error.to_string());
            RpcError::internal(ctx.redact_str(&format!("list_session_notes failed: {clean}")))
        })?;
        for note in &mut notes {
            let clean = scrub_with_redactor(&stack.redactor, &note.body);
            note.body = ctx.redact_str(&clean);
        }
        Ok(NotesListResult {
            session_id: session.meta.session_id,
            notes,
        })
    }

    pub(super) async fn handle_notes_add(
        &self,
        params: NotesAddParams,
        ctx: RpcContext,
    ) -> Result<NotesAddResult, RpcError> {
        let session = self.resolve_session(params.session_id, &ctx, false).await?;
        let mut guard = session.stack.lock().await;
        let Some(stack) = guard.as_mut() else {
            return Err(RpcError::session_not_found("session is closed"));
        };
        let clean_body = scrub_with_redactor(&stack.redactor, &params.body);
        let note = SessionNote {
            id: params.id,
            body: ctx.redact_str(&clean_body),
            created_at_unix_ms: now_unix_ms(),
            pinned: params.pinned,
        };
        let stored = stack
            .coordinator
            .add_session_note(note)
            .await
            .map_err(|error| {
                let clean = scrub_with_redactor(&stack.redactor, &error.to_string());
                RpcError::internal(ctx.redact_str(&format!("add_session_note failed: {clean}")))
            })?;
        Ok(NotesAddResult {
            session_id: session.meta.session_id,
            note: stored,
        })
    }

    pub(super) async fn handle_notes_remove(
        &self,
        params: NotesRemoveParams,
        ctx: RpcContext,
    ) -> Result<NotesRemoveResult, RpcError> {
        let session = self.resolve_session(params.session_id, &ctx, false).await?;
        let mut guard = session.stack.lock().await;
        let Some(stack) = guard.as_mut() else {
            return Err(RpcError::session_not_found("session is closed"));
        };
        let removed = stack
            .coordinator
            .remove_session_note(&params.id)
            .await
            .map_err(|error| RpcError::internal(format!("remove_session_note failed: {error}")))?;
        Ok(NotesRemoveResult {
            session_id: session.meta.session_id,
            id: params.id,
            removed,
        })
    }

    pub(super) async fn handle_notes_clear(
        &self,
        params: NotesClearParams,
        ctx: RpcContext,
    ) -> Result<NotesClearResult, RpcError> {
        let session = self.resolve_session(params.session_id, &ctx, false).await?;
        let mut guard = session.stack.lock().await;
        let Some(stack) = guard.as_mut() else {
            return Err(RpcError::session_not_found("session is closed"));
        };
        let cleared = if params.include_pinned {
            stack
                .coordinator
                .clear_session_notes()
                .await
                .map_err(|error| {
                    RpcError::internal(format!("clear_session_notes failed: {error}"))
                })?
        } else {
            let notes = stack.coordinator.list_session_notes().map_err(|error| {
                RpcError::internal(format!("list_session_notes failed: {error}"))
            })?;
            let mut removed_count = 0usize;
            for note in notes {
                if !note.pinned
                    && stack
                        .coordinator
                        .remove_session_note(&note.id)
                        .await
                        .map_err(|error| {
                            RpcError::internal(format!("remove_session_note failed: {error}"))
                        })?
                {
                    removed_count = removed_count.saturating_add(1);
                }
            }
            removed_count
        };
        Ok(NotesClearResult {
            session_id: session.meta.session_id,
            cleared,
        })
    }

    pub(super) async fn handle_notes_pin(
        &self,
        params: NotesPinParams,
        ctx: RpcContext,
    ) -> Result<NotesPinResult, RpcError> {
        let session = self.resolve_session(params.session_id, &ctx, false).await?;
        let mut guard = session.stack.lock().await;
        let Some(stack) = guard.as_mut() else {
            return Err(RpcError::session_not_found("session is closed"));
        };
        let notes = stack
            .coordinator
            .list_session_notes()
            .map_err(|error| RpcError::internal(format!("list_session_notes failed: {error}")))?;
        let Some(mut existing) = notes.into_iter().find(|note| note.id == params.id) else {
            return Err(RpcError::not_found(format!(
                "session note `{}` not found",
                params.id
            )));
        };
        existing.pinned = params.pinned;
        let updated = stack
            .coordinator
            .add_session_note(existing)
            .await
            .map_err(|error| RpcError::internal(format!("notes_pin failed: {error}")))?;
        Ok(NotesPinResult {
            session_id: session.meta.session_id,
            note: updated,
        })
    }

    pub(super) async fn handle_todo_list(
        &self,
        params: TodoListParams,
        ctx: RpcContext,
    ) -> Result<TodoListResult, RpcError> {
        let session = self.resolve_session(params.session_id, &ctx, false).await?;
        let items = session
            .meta
            .todos
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Ok(TodoListResult {
            session_id: session.meta.session_id,
            items,
        })
    }

    pub(super) async fn handle_todo_set(
        &self,
        params: TodoSetParams,
        ctx: RpcContext,
    ) -> Result<TodoSetResult, RpcError> {
        let session = self.resolve_session(params.session_id, &ctx, false).await?;
        session
            .meta
            .todos
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone_from(&params.items);
        Ok(TodoSetResult {
            session_id: session.meta.session_id,
            items: params.items,
        })
    }

    pub(super) async fn handle_todo_update(
        &self,
        params: TodoUpdateParams,
        ctx: RpcContext,
    ) -> Result<TodoUpdateResult, RpcError> {
        let session = self.resolve_session(params.session_id, &ctx, false).await?;
        let mut todos = session
            .meta
            .todos
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(item) = todos.iter_mut().find(|entry| entry.id == params.id) else {
            return Err(RpcError::not_found(format!(
                "todo item `{}` not found",
                params.id.as_str()
            )));
        };
        item.status = params.status;
        if let Some(title) = params.title {
            item.title = title;
        }
        Ok(TodoUpdateResult {
            session_id: session.meta.session_id,
            item: item.clone(),
        })
    }

    pub(super) async fn handle_todo_clear(
        &self,
        params: TodoClearParams,
        ctx: RpcContext,
    ) -> Result<TodoClearResult, RpcError> {
        let session = self.resolve_session(params.session_id, &ctx, false).await?;
        let mut todos = session
            .meta
            .todos
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let cleared = todos.len();
        todos.clear();
        Ok(TodoClearResult {
            session_id: session.meta.session_id,
            cleared,
        })
    }

    pub(super) fn handle_auth_status(&self, params: &AuthStatusParams) -> AuthStatusResult {
        let mut providers = Vec::new();
        let statuses = discover_provider_statuses_in(
            self.base_opts.oms_agent_dir.as_deref(),
            Some(&self.base_opts.data_dir),
        );
        for status in statuses {
            let kind = status.kind;
            if let Some(filter) = &params.provider {
                if filter.as_str() != kind.as_str() {
                    continue;
                }
            }
            let Ok(provider_id) = ProviderId::new(kind.as_str()) else {
                continue;
            };
            let authenticated = status.configured && status.compiled;
            providers.push(RpcAuthProviderStatus {
                provider: provider_id,
                authenticated,
                account_label: None,
                secret_handle: None,
                expires_at_unix_ms: None,
                can_rotate: false,
            });
        }
        AuthStatusResult { providers }
    }
}
