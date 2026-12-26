//! Extended ACP protocol handlers (`authenticate`, `session/list`, `session/resume`,
//! `session/close`, `session/set_mode`, `session/set_config_option`, slash commands, and
//! capability snapshots) for [`super::LiveAcpBackend`].

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{Arc, PoisonError, atomic::Ordering},
};

use oms_contracts::{
    CompactionMode, EffortPolicy, ExecutionContextScope, SessionId, ThinkingEffort,
};
use oms_frontend_acp::{
    ACP_CONFIG_MODE_ID, ACP_CONFIG_MODEL_ID, ACP_CONFIG_THINKING_ID, ACP_DEFAULT_MODE_ID,
    ACP_PLAN_MODE_ID, AcpAuthMethod, AcpAvailableCommand, AcpClientProfile, AcpConfigValue,
    AcpError, AcpSessionConfigOption, AcpSessionInfo, AcpSessionModeState, AcpSessionStateSnapshot,
    AcpSlashCommandOutcome, AuthenticateParams, AuthenticateResult, CloseSessionParams,
    CloseSessionResult, ListSessionsParams, ListSessionsResult, LoadSessionParams,
    ResumeSessionParams, ResumeSessionResult, SessionUpdate, SetSessionConfigOptionParams,
    SetSessionConfigOptionResult, SetSessionModeParams, SetSessionModeResult,
    build_standard_config_options, canonical_session_key, default_builtin_commands,
    parse_thinking_config_value, validate_model_selector,
};
use oms_runtime::CompactionRequest;
use oms_sdk::SdkError;
use oms_storage_sqlite::{SessionSummary, SqliteSessionStore};

use super::{LiveAcpBackend, LiveAcpSession, close_session, move_waiting_notes};
use crate::{
    config::{ExecutionModeChoice, OmsNextConfig},
    providers::choose_model,
    runtime_stack::{RuntimeLaunchOptions, scrub_with_redactor},
    session_resume::{is_from_elsewhere, is_subagent_title, open_session_store, workspace_scope},
};

/// Map `oms-next` execution mode choices onto canonical ACP mode identifiers.
pub(super) const fn acp_mode_id(mode: ExecutionModeChoice) -> &'static str {
    match mode {
        ExecutionModeChoice::Plan => ACP_PLAN_MODE_ID,
        ExecutionModeChoice::Normal | ExecutionModeChoice::Explore => ACP_DEFAULT_MODE_ID,
    }
}

/// Parse an ACP mode identifier (`default` or `plan`) into `ExecutionModeChoice`.
fn parse_acp_mode(mode_id: &str) -> Result<ExecutionModeChoice, AcpError> {
    match mode_id.trim() {
        ACP_DEFAULT_MODE_ID => Ok(ExecutionModeChoice::Normal),
        ACP_PLAN_MODE_ID => Ok(ExecutionModeChoice::Plan),
        other => Err(AcpError::InvalidParams(format!(
            "unsupported ACP session mode `{other}` (expected `{ACP_DEFAULT_MODE_ID}` or `{ACP_PLAN_MODE_ID}`)"
        ))),
    }
}

/// Parse a configured effort string into an [`EffortPolicy`].
pub(super) fn effort_policy_from_str(raw: &str) -> EffortPolicy {
    if raw.eq_ignore_ascii_case("auto") {
        EffortPolicy::Auto
    } else {
        raw.parse::<ThinkingEffort>()
            .map_or(EffortPolicy::Auto, EffortPolicy::Persistent)
    }
}

impl LiveAcpBackend {
    /// Non-secret auth methods advertised during `initialize` (`R19`).
    pub(super) fn advertised_auth_methods(profile: &AcpClientProfile) -> Vec<AcpAuthMethod> {
        AcpAuthMethod::defaults(profile.auth.terminal)
    }

    /// Handle ACP `authenticate` without ever exposing raw credentials (`R19`, `CS-54`).
    pub(super) fn handle_authenticate(
        &self,
        params: &AuthenticateParams,
    ) -> Result<AuthenticateResult, AcpError> {
        let method_id = params.method_id.trim().to_owned();
        match method_id.as_str() {
            "agent" => {
                let configured = self.cfg.default_provider.is_some()
                    || has_configured_broker_credentials(&self.base_opts.data_dir);
                Ok(AuthenticateResult {
                    authenticated: configured,
                    method_id,
                    method_type: Some("agent".to_owned()),
                })
            }
            "env" => {
                let has_env = [
                    "OMS_API_KEY",
                    "OPENAI_API_KEY",
                    "ANTHROPIC_API_KEY",
                    "GEMINI_API_KEY",
                    "GOOGLE_API_KEY",
                    "OPENROUTER_API_KEY",
                    "XAI_API_KEY",
                ]
                .iter()
                .any(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()));
                Ok(AuthenticateResult {
                    authenticated: has_env,
                    method_id,
                    method_type: Some("env_var".to_owned()),
                })
            }
            "oauth" => {
                let has_broker = has_configured_broker_credentials(&self.base_opts.data_dir);
                Ok(AuthenticateResult {
                    authenticated: has_broker,
                    method_id,
                    method_type: Some("oauth".to_owned()),
                })
            }
            "terminal" => Ok(AuthenticateResult {
                authenticated: false,
                method_id,
                method_type: Some("terminal".to_owned()),
            }),
            other => Err(AcpError::InvalidParams(format!(
                "unknown ACP auth method `{other}`"
            ))),
        }
    }

    /// Execute ACP `session/list` against durable SQLite storage merged with active sessions.
    pub(super) async fn handle_list_sessions(
        &self,
        params: ListSessionsParams,
    ) -> Result<ListSessionsResult, AcpError> {
        let offset = params.parsed_offset()?;
        let limit = params.effective_limit();
        let cwd_filter = params
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());

        let open: Vec<Arc<LiveAcpSession>> = self.sessions.lock().await.values().cloned().collect();
        // The store knows the scope of a workspace, but not its path, which the client needs. So
        // without a filter, only sessions of the folders that are in use here can be listed.
        let folders: Vec<(String, ExecutionContextScope)> = match cwd_filter {
            Some(cwd) => vec![Path::new(cwd)],
            None => std::iter::once(&self.base_opts.workspace)
                .chain(open.iter().map(|session| &session.meta.workspace))
                .map(PathBuf::as_path)
                .collect(),
        }
        .into_iter()
        .filter_map(|folder| Some((folder.display().to_string(), self.scope_of(folder)?)))
        .collect();

        // Open sessions come first, so that a new one appears at once.
        let is_listed = |workspace: &Path| {
            cwd_filter.is_none()
                || self
                    .scope_of(workspace)
                    .is_some_and(|scope| folders.iter().any(|(_, listed)| *listed == scope))
        };
        let mut rows: Vec<AcpSessionInfo> = open
            .iter()
            .filter(|session| is_listed(&session.meta.workspace))
            .map(|session| AcpSessionInfo {
                session_id: session.meta.session_id.clone(),
                cwd: Some(session.meta.workspace.display().to_string()),
                title: None,
                updated_at: None,
                branch_id: session.meta.branch_id.load(Ordering::Acquire),
                lease_epoch: session.meta.lease_epoch.load(Ordering::Acquire),
                meta: None,
            })
            .collect();

        if let Some(store) = open_session_store(&self.base_opts.data_dir).map_err(AcpError::Io)? {
            let open_ids: BTreeSet<u64> =
                open.iter().map(|session| session.meta.numeric_id).collect();
            let folder_of = |summary: &SessionSummary| {
                let is_hidden = open_ids.contains(&summary.header.session_id.as_u64())
                    || is_subagent_title(summary.title.as_deref());
                folders
                    .iter()
                    .find(|(_, scope)| !is_hidden && !is_from_elsewhere(&summary.header, scope))
                    .map(|(cwd, _)| cwd.clone())
            };
            // One more than the page needs tells whether there is another page.
            let wanted = offset.saturating_add(limit).saturating_add(1);
            let stored = stored_sessions(&store, wanted, folder_of)
                .map_err(|error| AcpError::Io(format!("failed listing sessions: {error}")))?;
            rows.extend(stored.into_iter().map(|(cwd, summary)| AcpSessionInfo {
                session_id: canonical_session_key(&format!(
                    "sess-{}",
                    summary.header.session_id.as_u64()
                )),
                cwd: Some(cwd),
                title: summary.title,
                updated_at: Some(iso_8601(summary.header.updated_at_unix_ms)),
                branch_id: summary.header.active_branch_id.as_u64(),
                lease_epoch: summary.header.lease_epoch.as_u64(),
                meta: None,
            }));
        }

        let total = rows.len();
        let page: Vec<AcpSessionInfo> = rows.into_iter().skip(offset).take(limit).collect();
        let next_offset = offset.saturating_add(page.len());
        let next_cursor = (next_offset < total).then(|| next_offset.to_string());

        Ok(ListSessionsResult {
            sessions: page,
            next_cursor,
        })
    }

    /// The scope that sessions in `workspace` have, or `None` if no session can run there.
    fn scope_of(&self, workspace: &Path) -> Option<ExecutionContextScope> {
        workspace_scope(&RuntimeLaunchOptions {
            workspace: workspace.to_path_buf(),
            ..self.base_opts.clone()
        })
        .ok()
    }

    /// Execute ACP `session/resume` returning enriched mode & config snapshots.
    pub(super) async fn handle_resume_session(
        &self,
        params: ResumeSessionParams,
    ) -> Result<ResumeSessionResult, AcpError> {
        use oms_frontend_acp::AcpSessionBackend as _;

        let loaded = self
            .load_session(LoadSessionParams {
                session_id: params.session_id,
                branch_id: params.branch_id,
                cwd: params.cwd,
            })
            .await?;
        let snapshot = self.build_session_snapshot(&loaded.session_id).await;
        Ok(ResumeSessionResult {
            session_id: loaded.session_id,
            resolved_session_id: None,
            workspace_handle: None,
            branch_id: loaded.branch_id,
            lease_epoch: loaded.lease_epoch,
            resumed: loaded.loaded,
            modes: snapshot.as_ref().and_then(|snap| snap.modes.clone()),
            config_options: snapshot.map_or_else(Vec::new, |snap| snap.config_options),
        })
    }

    /// Execute ACP `session/close`: remove session, cancel active turn, and tear down cleanly.
    pub(super) async fn handle_close_session(
        &self,
        params: CloseSessionParams,
    ) -> Result<CloseSessionResult, AcpError> {
        // A change of the session that runs now would put it back into the list.
        let _changing = self.load_lock.lock().await;
        let canonical = canonical_session_key(&params.session_id);
        let removed = {
            let mut guard = self.sessions.lock().await;
            guard
                .remove(&canonical)
                .or_else(|| guard.remove(&params.session_id))
        };
        let Some(session) = removed else {
            return Err(AcpError::SessionNotFound(params.session_id));
        };
        let session_id = session.meta.session_id.clone();
        self.wiring
            .approval_memory()
            .forget_session(SessionId::new(session.meta.numeric_id));
        session.meta.cancel_turn();
        close_session(session).await;
        Ok(CloseSessionResult {
            closed: true,
            session_id,
        })
    }

    /// Execute ACP `session/set_mode`, hot-swapping the underlying session stack so mode
    /// restrictions take immediate effect on subsequent turns.
    pub(super) async fn handle_set_session_mode(
        &self,
        params: SetSessionModeParams,
    ) -> Result<SetSessionModeResult, AcpError> {
        let mode_choice = parse_acp_mode(&params.mode_id)?;
        let mode_id = acp_mode_id(mode_choice).to_owned();
        let rebuilt = self
            .rebuild_session(&params.session_id, |_, opts| {
                opts.mode_override = Some(mode_choice);
                Ok(())
            })
            .await?;

        let snapshot = self.snapshot_for_session(&rebuilt);
        Ok(SetSessionModeResult {
            session_id: rebuilt.meta.session_id.clone(),
            current_mode_id: mode_id,
            modes: snapshot.modes,
            config_options: snapshot.config_options,
        })
    }

    /// Execute ACP `session/set_config_option` (`mode`, `model`, `thinking`).
    pub(super) async fn handle_set_session_config_option(
        &self,
        params: SetSessionConfigOptionParams,
    ) -> Result<SetSessionConfigOptionResult, AcpError> {
        let raw_value = match params.value {
            AcpConfigValue::String(value) => value,
            AcpConfigValue::Boolean(flag) => flag.to_string(),
        };
        match params.config_id.as_str() {
            ACP_CONFIG_MODE_ID => {
                let res = self
                    .handle_set_session_mode(SetSessionModeParams {
                        session_id: params.session_id,
                        mode_id: raw_value,
                    })
                    .await?;
                Ok(SetSessionConfigOptionResult {
                    config_options: res.config_options,
                    current_mode_id: Some(res.current_mode_id),
                })
            }
            ACP_CONFIG_MODEL_ID => {
                validate_model_selector(&raw_value)?;
                let rebuilt = self
                    .rebuild_session(&params.session_id, |cfg, opts| {
                        choose_model(cfg, opts, &raw_value)
                            .map(drop)
                            .map_err(AcpError::InvalidParams)
                    })
                    .await?;
                let snapshot = self.snapshot_for_session(&rebuilt);
                Ok(SetSessionConfigOptionResult {
                    config_options: snapshot.config_options,
                    current_mode_id: None,
                })
            }
            ACP_CONFIG_THINKING_ID => {
                let effort = parse_thinking_config_value(&raw_value)?;
                let rebuilt = self
                    .rebuild_session(&params.session_id, |_, opts| {
                        opts.thinking_effort_override = match effort {
                            EffortPolicy::Auto | EffortPolicy::Inherit => None,
                            EffortPolicy::Persistent(level) => Some(level.as_str().to_owned()),
                        };
                        Ok(())
                    })
                    .await?;
                let snapshot = self.snapshot_for_session(&rebuilt);
                Ok(SetSessionConfigOptionResult {
                    config_options: snapshot.config_options,
                    current_mode_id: None,
                })
            }
            other => Err(AcpError::InvalidParams(format!(
                "unknown ACP config option `{other}`"
            ))),
        }
    }

    /// Build a live snapshot of mode, config options, and slash commands for `session_id`.
    pub(super) async fn build_session_snapshot(
        &self,
        session_id: &str,
    ) -> Option<AcpSessionStateSnapshot> {
        let session = self.lookup_session(session_id).await.ok()?;
        Some(self.snapshot_for_session(&session))
    }

    /// Return the advertised ACP slash commands for a session.
    pub(super) fn list_available_commands() -> Vec<AcpAvailableCommand> {
        default_builtin_commands()
    }

    /// Dispatch a parsed `/command [args]` ACP slash command prior to running a provider turn.
    pub(super) async fn handle_slash_command(
        &self,
        session_id: &str,
        command: &str,
        args: &str,
    ) -> Result<AcpSlashCommandOutcome, AcpError> {
        let session = self.lookup_session(session_id).await?;
        let canonical = session.meta.session_id.clone();

        match command {
            "help" | "?" => {
                let commands = Self::list_available_commands();
                let mut lines = vec!["Available ACP commands:".to_owned()];
                for cmd in &commands {
                    lines.push(format!("  /{}: {}", cmd.name, cmd.description));
                }
                Ok(AcpSlashCommandOutcome::Consumed {
                    output: Some(lines.join("\n")),
                    updates: Vec::new(),
                    usage: None,
                })
            }
            "commands" => {
                let commands = Self::list_available_commands();
                Ok(AcpSlashCommandOutcome::Consumed {
                    output: Some(format!("Advertised {} ACP commands.", commands.len())),
                    updates: vec![SessionUpdate::AvailableCommandsUpdate {
                        available_commands: commands,
                    }],
                    usage: None,
                })
            }
            "mode" => {
                let target = args.trim();
                if target.is_empty() {
                    let current = session
                        .meta
                        .current_mode
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone();
                    return Ok(AcpSlashCommandOutcome::Consumed {
                        output: Some(format!("Current ACP session mode: `{current}`.")),
                        updates: Vec::new(),
                        usage: None,
                    });
                }
                let res = self
                    .handle_set_session_mode(SetSessionModeParams {
                        session_id: canonical,
                        mode_id: target.to_owned(),
                    })
                    .await?;
                Ok(AcpSlashCommandOutcome::Consumed {
                    output: Some(format!("Switched mode to `{}`.", res.current_mode_id)),
                    updates: vec![
                        SessionUpdate::CurrentModeUpdate {
                            current_mode_id: res.current_mode_id,
                        },
                        SessionUpdate::ConfigOptionUpdate {
                            config_options: res.config_options,
                        },
                    ],
                    usage: None,
                })
            }
            "model" | "models" => {
                let target = args.trim();
                if target.is_empty() {
                    let current = session
                        .meta
                        .current_model
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone();
                    return Ok(AcpSlashCommandOutcome::Consumed {
                        output: Some(format!("Active model: `{current}`.")),
                        updates: Vec::new(),
                        usage: None,
                    });
                }
                let res = self
                    .handle_set_session_config_option(SetSessionConfigOptionParams {
                        session_id: canonical,
                        config_id: ACP_CONFIG_MODEL_ID.to_owned(),
                        value: AcpConfigValue::String(target.to_owned()),
                    })
                    .await?;
                Ok(AcpSlashCommandOutcome::Consumed {
                    output: Some(format!("Switched model to `{target}`.")),
                    updates: vec![SessionUpdate::ConfigOptionUpdate {
                        config_options: res.config_options,
                    }],
                    usage: None,
                })
            }
            "thinking" | "effort" => {
                let target = args.trim();
                if target.is_empty() {
                    let current = *session
                        .meta
                        .current_effort
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    return Ok(AcpSlashCommandOutcome::Consumed {
                        output: Some(format!("Current reasoning effort policy: `{current:?}`.")),
                        updates: Vec::new(),
                        usage: None,
                    });
                }
                let res = self
                    .handle_set_session_config_option(SetSessionConfigOptionParams {
                        session_id: canonical,
                        config_id: ACP_CONFIG_THINKING_ID.to_owned(),
                        value: AcpConfigValue::String(target.to_owned()),
                    })
                    .await?;
                Ok(AcpSlashCommandOutcome::Consumed {
                    output: Some(format!("Updated reasoning effort to `{target}`.")),
                    updates: vec![SessionUpdate::ConfigOptionUpdate {
                        config_options: res.config_options,
                    }],
                    usage: None,
                })
            }
            "usage" => {
                let last_usage = session
                    .meta
                    .prompt_usage
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .values()
                    .next_back()
                    .cloned();
                let output = match &last_usage {
                    Some(usage) => format!(
                        "Last turn usage: {} input, {} output ({} total tokens).",
                        usage.input_tokens, usage.output_tokens, usage.total_tokens
                    ),
                    None => "No completed turns recorded in this session yet.".to_owned(),
                };
                Ok(AcpSlashCommandOutcome::Consumed {
                    output: Some(output),
                    updates: Vec::new(),
                    usage: last_usage,
                })
            }
            "clear-approvals" => {
                let acp_cleared = self
                    .wiring
                    .approval_memory()
                    .forget_session(SessionId::new(session.meta.numeric_id));
                let runtime_cleared = {
                    let mut guard = session.stack.lock().await;
                    guard
                        .as_mut()
                        .map_or(0, |stack| stack.coordinator.forget_all_session_approvals())
                };
                let total = acp_cleared.saturating_add(runtime_cleared);
                Ok(AcpSlashCommandOutcome::Consumed {
                    output: Some(format!(
                        "Cleared {total} remembered session-scoped approval(s)."
                    )),
                    updates: Vec::new(),
                    usage: None,
                })
            }
            "compact" => {
                let focus = (!args.trim().is_empty()).then(|| args.trim().to_owned());
                let mut guard = session.stack.lock().await;
                let Some(stack) = guard.as_mut() else {
                    return Err(AcpError::SessionNotFound(canonical));
                };
                let result = stack
                    .coordinator
                    .compact_session_with_options(CompactionRequest {
                        context_limit_tokens: stack.provider_spec.context_window_tokens.max(1),
                        mode: CompactionMode::Soft,
                        focus,
                        force_below_hysteresis: true,
                    })
                    .await
                    .map_err(|error| format_compaction_error(&stack.redactor, &error))?;
                Ok(AcpSlashCommandOutcome::Consumed {
                    output: Some(format!(
                        "Compacted session: {} -> {} tokens ({} -> {} messages).",
                        result.before_tokens,
                        result.after_tokens,
                        result.messages_before,
                        result.messages_after
                    )),
                    updates: Vec::new(),
                    usage: None,
                })
            }
            _ => Ok(AcpSlashCommandOutcome::NotHandled),
        }
    }

    /// Restart the runtime of a session with the options that `change` sets. The transcript and the
    /// waiting steering notes stay. If the new runtime does not start, the old one goes on.
    async fn rebuild_session(
        &self,
        session_id: &str,
        change: impl FnOnce(&OmsNextConfig, &mut RuntimeLaunchOptions) -> Result<(), AcpError> + Send,
    ) -> Result<Arc<LiveAcpSession>, AcpError> {
        // Two changes at once must build on each other, so the options are read under the lock.
        let _changing = self.load_lock.lock().await;
        let existing = self.lookup_session(session_id).await?;
        let mut next_opts = existing.launch_opts.clone();
        next_opts.session_id = Some(existing.meta.numeric_id);
        next_opts.branch_id = Some(existing.meta.branch_id.load(Ordering::Acquire));
        next_opts.require_existing_session = true;
        change(&existing.cfg, &mut next_opts)?;
        let rebuilt = self
            .build_live_session(next_opts, existing.parent_session_id.clone())
            .await?;

        let key = rebuilt.meta.session_id.clone();
        let moved = {
            let mut guard = self.sessions.lock().await;
            guard.insert(key, Arc::clone(&rebuilt));
            move_waiting_notes(&existing.meta, &rebuilt.meta)
        };
        existing.meta.cancel_turn();
        close_session(Arc::clone(&existing)).await;
        moved?;
        move_waiting_notes(&existing.meta, &rebuilt.meta)?;
        Ok(rebuilt)
    }

    fn snapshot_for_session(&self, session: &LiveAcpSession) -> AcpSessionStateSnapshot {
        let current_mode = session
            .meta
            .current_mode
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let current_model = session
            .meta
            .current_model
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let current_effort = *session
            .meta
            .current_effort
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut available_models = Vec::new();
        if let Some(default_model) = &self.cfg.default_model {
            available_models.push(default_model.clone());
        }
        let config_options: Vec<AcpSessionConfigOption> = build_standard_config_options(
            &current_mode,
            &current_model,
            &available_models,
            current_effort,
        );
        AcpSessionStateSnapshot {
            modes: Some(AcpSessionModeState::default_modes(current_mode)),
            config_options,
            available_commands: Self::list_available_commands(),
        }
    }
}

/// The sessions of `store` that `folder_of` knows the folder of, the most recently used one first.
/// At least `wanted` of them, if there are so many.
fn stored_sessions(
    store: &SqliteSessionStore,
    wanted: usize,
    folder_of: impl Fn(&SessionSummary) -> Option<String>,
) -> Result<Vec<(String, SessionSummary)>, SdkError> {
    let mut limit = wanted;
    loop {
        let summaries = store.list_recent_sessions(limit)?;
        let is_all = summaries.len() < limit;
        let found: Vec<_> = summaries
            .into_iter()
            .filter_map(|summary| Some((folder_of(&summary)?, summary)))
            .collect();
        if is_all || found.len() >= wanted {
            return Ok(found);
        }
        limit = limit.saturating_mul(4);
    }
}

/// A time as ISO 8601 in UTC, for example `2026-01-31T08:05:09.007Z`.
fn iso_8601(unix_ms: u64) -> String {
    const MS_PER_DAY: u64 = 86_400_000;
    // Counted from March 1 of the year 0, a leap day is the last day of its year. This is
    // `civil_from_days` by Howard Hinnant.
    let day = unix_ms / MS_PER_DAY + 719_468;
    let (era, day_of_era) = (day / 146_097, day % 146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let months_since_march = (5 * day_of_year + 2) / 153;
    let day_of_month = day_of_year - (153 * months_since_march + 2) / 5 + 1;
    let month = (months_since_march + 2) % 12 + 1;
    let year = era * 400 + year_of_era + u64::from(month <= 2);

    let ms = unix_ms % MS_PER_DAY;
    format!(
        "{year:04}-{month:02}-{day_of_month:02}T{:02}:{:02}:{:02}.{:03}Z",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1_000 % 60,
        ms % 1_000
    )
}

fn format_compaction_error(
    redactor: &oms_security_runtime::StreamingLiteralRedactor,
    error: &impl ToString,
) -> AcpError {
    let clean = scrub_with_redactor(redactor, &error.to_string());
    AcpError::Io(format!("compaction failed: {clean}"))
}

fn has_configured_broker_credentials(data_dir: &Path) -> bool {
    #[cfg(feature = "auth")]
    {
        if let Ok(Some(store)) = crate::auth::open_existing_credential_store(data_dir, None) {
            if let Ok(entries) = store.list_metadata(None) {
                return !entries.is_empty();
            }
        }
    }
    #[cfg(not(feature = "auth"))]
    let _ = data_dir;
    false
}

#[cfg(test)]
mod tests {
    use oms_security_runtime::{ProtectedSecret, StreamingLiteralRedactor};

    use super::*;

    #[test]
    fn times_are_written_as_iso_8601() {
        for (unix_ms, text) in [
            (0, "1970-01-01T00:00:00.000Z"),
            (951_782_400_000, "2000-02-29T00:00:00.000Z"),
            (1_735_689_599_999, "2024-12-31T23:59:59.999Z"),
            (1_740_787_200_000, "2025-03-01T00:00:00.000Z"),
        ] {
            assert_eq!(iso_8601(unix_ms), text);
        }
    }

    #[test]
    fn acp_compaction_error_scrubs_registered_session_secrets() {
        let secret = "opaque-acp-compaction-secret-424242";
        let redactor = StreamingLiteralRedactor::with_default_limit(vec![ProtectedSecret::new(
            "provider-token",
            secret.as_bytes().to_vec(),
            b"[REDACTED]".to_vec(),
        )])
        .unwrap();
        let err = format_compaction_error(&redactor, &format!("provider 401 token={secret}"));
        let rendered = err.to_string();
        assert!(
            !rendered.contains(secret),
            "ACP compaction error leaked session secret: {rendered}"
        );
        assert!(rendered.contains("[REDACTED]"), "{rendered}");
    }
}
