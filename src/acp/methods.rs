//! Extended ACP protocol handlers (`authenticate`, `session/list`, `session/resume`,
//! `session/close`, `session/set_mode`, `session/set_config_option`, slash commands, and
//! capability snapshots) for [`super::LiveAcpBackend`].

use std::sync::{Arc, PoisonError, atomic::Ordering};

use oms_contracts::{CompactionMode, EffortPolicy, SessionId, ThinkingEffort};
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
use oms_storage_sqlite::SqliteSessionStore;

use super::{LiveAcpBackend, LiveAcpSession, close_session, move_waiting_notes};
use crate::{config::ExecutionModeChoice, runtime_stack::scrub_with_redactor};

const CONTEXT_LIMIT_FALLBACK_TOKENS: u64 = 128_000;

/// Map `oms-next` execution mode choices onto canonical ACP mode identifiers.
pub(super) const fn acp_mode_id(mode: ExecutionModeChoice) -> &'static str {
    match mode {
        ExecutionModeChoice::Plan | ExecutionModeChoice::Prewalk => ACP_PLAN_MODE_ID,
        ExecutionModeChoice::Normal | ExecutionModeChoice::Explore | ExecutionModeChoice::Goal => {
            ACP_DEFAULT_MODE_ID
        }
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

        let mut rows: Vec<AcpSessionInfo> = Vec::new();
        let mut seen = std::collections::BTreeSet::new();

        // Include open live sessions first so newly created sessions appear immediately.
        {
            let guard = self.sessions.lock().await;
            for session in guard.values() {
                let workspace = session.meta.workspace.display().to_string();
                if let Some(filter) = cwd_filter {
                    if workspace != filter {
                        continue;
                    }
                }
                seen.insert(session.meta.session_id.clone());
                rows.push(AcpSessionInfo {
                    session_id: session.meta.session_id.clone(),
                    cwd: Some(workspace),
                    title: None,
                    updated_at: None,
                    branch_id: session.meta.branch_id.load(Ordering::Acquire),
                    lease_epoch: session.meta.lease_epoch.load(Ordering::Acquire),
                    meta: None,
                });
            }
        }

        // Merge durable sessions from `sessions.sqlite`.
        let db_path = self.base_opts.data_dir.join("sessions.sqlite");
        if db_path.is_file() {
            let store = SqliteSessionStore::open(&db_path).map_err(|error| {
                AcpError::Io(format!("failed opening sessions.sqlite: {error}"))
            })?;
            let fetch_cap = offset.saturating_add(limit).saturating_add(64);
            let summaries = store
                .list_recent_sessions(fetch_cap)
                .map_err(|error| AcpError::Io(format!("failed listing sessions: {error}")))?;
            for summary in summaries {
                let key =
                    canonical_session_key(&format!("sess-{}", summary.header.session_id.as_u64()));
                if seen.contains(&key) {
                    continue;
                }
                if cwd_filter.is_some() {
                    // Durable summaries store opaque workspace handles rather than raw paths;
                    // filter out unmatched sessions when an explicit `cwd` filter is requested.
                    continue;
                }
                seen.insert(key.clone());
                rows.push(AcpSessionInfo {
                    session_id: key,
                    cwd: None,
                    title: summary.title,
                    updated_at: Some(summary.header.updated_at_unix_ms.to_string()),
                    branch_id: summary.header.active_branch_id.as_u64(),
                    lease_epoch: summary.header.lease_epoch.as_u64(),
                    meta: None,
                });
            }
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

    /// Execute ACP `session/resume` returning enriched mode & config snapshots.
    pub(super) async fn handle_resume_session(
        &self,
        params: ResumeSessionParams,
    ) -> Result<ResumeSessionResult, AcpError> {
        use oms_frontend_acp::AcpSessionBackend as _;

        if !params.mcp_servers.is_empty() {
            self.validate_session_mcp_servers(&params.mcp_servers)
                .await?;
        }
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
        let existing = self.lookup_session(&params.session_id).await?;

        let mut next_opts = existing.launch_opts.clone();
        next_opts.session_id = Some(existing.meta.numeric_id);
        next_opts.branch_id = Some(existing.meta.branch_id.load(Ordering::Acquire));
        next_opts.require_existing_session = true;
        next_opts.mode_override = Some(mode_choice);

        let rebuilt = self
            .replace_live_session(&existing, next_opts, Some(mode_id.clone()), None, None)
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
                let existing = self.lookup_session(&params.session_id).await?;
                let mut next_opts = existing.launch_opts.clone();
                next_opts.session_id = Some(existing.meta.numeric_id);
                next_opts.branch_id = Some(existing.meta.branch_id.load(Ordering::Acquire));
                next_opts.require_existing_session = true;
                next_opts.model_override = Some(raw_value.clone());

                let rebuilt = self
                    .replace_live_session(&existing, next_opts, None, Some(raw_value), None)
                    .await?;
                let snapshot = self.snapshot_for_session(&rebuilt);
                Ok(SetSessionConfigOptionResult {
                    config_options: snapshot.config_options,
                    current_mode_id: None,
                })
            }
            ACP_CONFIG_THINKING_ID => {
                let effort = parse_thinking_config_value(&raw_value)?;
                let existing = self.lookup_session(&params.session_id).await?;
                let mut next_opts = existing.launch_opts.clone();
                next_opts.session_id = Some(existing.meta.numeric_id);
                next_opts.branch_id = Some(existing.meta.branch_id.load(Ordering::Acquire));
                next_opts.require_existing_session = true;
                next_opts.thinking_effort_override = match effort {
                    EffortPolicy::Auto | EffortPolicy::Inherit => None,
                    EffortPolicy::Persistent(level) => Some(level.as_str().to_owned()),
                };

                let rebuilt = self
                    .replace_live_session(&existing, next_opts, None, None, Some(effort))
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
                    lines.push(format!("  /{} — {}", cmd.name, cmd.description));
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
                        context_limit_tokens: CONTEXT_LIMIT_FALLBACK_TOKENS,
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

    /// Atomically replace a live session with updated launch options while preserving waiting
    /// steering notes and never losing the previous session if rebuilding fails.
    async fn replace_live_session(
        &self,
        existing: &Arc<LiveAcpSession>,
        next_opts: crate::runtime_stack::RuntimeLaunchOptions,
        mode_override: Option<String>,
        selected_model: Option<String>,
        effort_override: Option<EffortPolicy>,
    ) -> Result<Arc<LiveAcpSession>, AcpError> {
        let _loading = self.load_lock.lock().await;
        let rebuilt = self
            .build_live_session(next_opts, existing.parent_session_id.clone())
            .await?;

        if let Some(mode) = mode_override {
            *rebuilt
                .meta
                .current_mode
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = mode;
        }
        if let Some(model) = selected_model {
            *rebuilt
                .meta
                .current_model
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = model;
        }
        if let Some(effort) = effort_override {
            *rebuilt
                .meta
                .current_effort
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = effort;
        }

        let key = rebuilt.meta.session_id.clone();
        let moved = {
            let mut guard = self.sessions.lock().await;
            guard.insert(key, Arc::clone(&rebuilt));
            move_waiting_notes(&existing.meta, &rebuilt.meta)
        };
        existing.meta.cancel_turn();
        close_session(Arc::clone(existing)).await;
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

fn format_compaction_error(
    redactor: &oms_security_runtime::StreamingLiteralRedactor,
    error: &impl ToString,
) -> AcpError {
    let clean = scrub_with_redactor(redactor, &error.to_string());
    AcpError::Io(format!("compaction failed: {clean}"))
}

fn has_configured_broker_credentials(data_dir: &std::path::Path) -> bool {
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
