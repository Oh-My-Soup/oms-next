//! End-to-end modular `SessionCoordinator` runtime stack assembly, secret redaction helpers,
//! and local/Mnemopi memory & Beads inspection utilities for `oms-next`.
//!
//! # Security Invariants
//! - `#![forbid(unsafe_code)]`
//! - Every optional subsystem (`memory-mnemopi`, `observer-observational`, `middleware-core`,
//!   `tool-board`) is strictly `#[cfg(feature = "...")]`-gated with zero dead code or unused
//!   imports across lean and full feature combinations.
//! - Workspace confinement (`resolve_workspace_policy` + `HostGrantStore::assert_outside_project`),
//!   live epoch fencing, brokered credentials, and streaming secret redaction are always enforced.

#![forbid(unsafe_code)]

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use oms_contracts::{
    AuthorizationDomain, BlobRef, BranchId, EngineEvent, EngineId, ExecutionContextScope,
    LeaseEpoch, ResourceHandleId, SessionId,
};
use oms_kernel::ApprovalMode;
use oms_memory_local::LocalMemorySystem;
use oms_runtime::{
    ApprovalPolicyConfig, AutoApproveTrustedChannel, ContributionBlobLoader, SessionCoordinator,
    SessionCoordinatorConfig, ToolHost, readonly_workspace_authority_layers,
};
use oms_sdk::{SdkError, SessionStore, TrustedApprovalChannel};
use oms_security_runtime::{
    BrokeredRoot, ConfinedFsCapBroker, DEFAULT_MAX_PATTERN_BYTES, LiveEpochFence, LiveEpochs,
    MIN_REDACTED_KEY_BYTES, ProtectedSecret, StreamingLiteralRedactor,
};
use oms_storage_sqlite::{SqliteSessionStore, session_blob_scope};
use oms_store::{HostGrantStore, StoreManager};
use serde::Serialize;
use serde_json::json;

use crate::{
    config::{
        self, ExecutionModeChoice, MemoryBackendChoice, ObserverChoice, OmsNextConfig, OmsResult,
        ToolPackPreset,
    },
    providers::{self, ResolvedProviderSpec, ThinkingDeltaHook},
    tools,
};

/// Explicit session creation vs resumption mode for [`RuntimeLaunchOptions`] (`H21`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionLaunchMode {
    CreateOrResume {
        session_id: Option<u64>,
        branch_id: Option<u64>,
    },
    CreateNew,
    LoadExisting {
        session_id: u64,
        branch_id: Option<u64>,
    },
}

impl Default for SessionLaunchMode {
    fn default() -> Self {
        Self::CreateOrResume {
            session_id: None,
            branch_id: None,
        }
    }
}

/// Options controlling how [`build_runtime_stack`] constructs or resumes a durable session.
#[derive(Debug, Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "public options struct; each bool is an independent launch flag that callers set by name"
)]
pub struct RuntimeLaunchOptions {
    pub workspace: PathBuf,
    pub data_dir: PathBuf,
    pub explicit_data_dir: bool,
    pub session_id: Option<u64>,
    pub branch_id: Option<u64>,
    pub require_existing_session: bool,
    pub provider_override: Option<String>,
    pub model_override: Option<String>,
    pub endpoint_override: Option<String>,
    pub thinking_effort_override: Option<String>,
    pub tools_override: Option<ToolPackPreset>,
    pub memory_override: Option<MemoryBackendChoice>,
    pub observer_override: Option<ObserverChoice>,
    pub mode_override: Option<ExecutionModeChoice>,
    pub goal_override: Option<String>,
    pub auto_approve: bool,
    pub yolo: bool,
    pub explicit_store_modules: Vec<String>,
    pub oms_agent_dir: Option<PathBuf>,
}

impl RuntimeLaunchOptions {
    /// Derive the normalized [`SessionLaunchMode`] represented by these launch options.
    pub fn launch_mode(&self) -> SessionLaunchMode {
        match (self.require_existing_session, self.session_id) {
            (true, Some(session_id)) => SessionLaunchMode::LoadExisting {
                session_id,
                branch_id: self.branch_id,
            },
            (false, None) => SessionLaunchMode::CreateNew,
            _ => SessionLaunchMode::CreateOrResume {
                session_id: self.session_id,
                branch_id: self.branch_id,
            },
        }
    }
}

/// Live wired runtime stack ready for CLI, TUI, or ACP turn execution.
pub struct ActiveRuntimeStack {
    pub coordinator: SessionCoordinator,
    pub tool_host: ToolHost,
    #[cfg(feature = "observer-observational")]
    observer_handle: Option<Arc<oms_observer_observational::ObservationalObserver>>,
    pub provider_spec: ResolvedProviderSpec,
    pub redactor: StreamingLiteralRedactor,
    pub active_tool_ids: Vec<String>,
    pub skipped_notices: Vec<String>,
    pub memory_label: String,
    pub observer_label: String,
    pub mode: ExecutionModeChoice,
    pub session_id: SessionId,
    pub branch_id: BranchId,
    pub workspace: PathBuf,
    pub data_dir: PathBuf,
}

impl ActiveRuntimeStack {
    /// Gracefully shut down the trajectory observer worker (`H26`), every confined RPC tool
    /// handle registered in the coordinator, and all supervised processes in `tool_host` (`L5`).
    ///
    /// Always runs every teardown step even if an earlier step returns an error, collecting all
    /// errors so no child process or background task leaks.
    pub async fn shutdown_gracefully(&mut self) -> Result<(), String> {
        let mut errors: Vec<String> = Vec::new();

        #[cfg(feature = "observer-observational")]
        if let Some(observer) = self.observer_handle.take() {
            observer.shutdown(std::time::Duration::from_secs(2)).await;
        }

        if let Err(err) = self.coordinator.tools().shutdown_confined_tools().await {
            errors.push(format!("confined tool registry shutdown failed: {err}"));
        }
        if let Err(err) = self.tool_host.shutdown_all().await {
            errors.push(format!("tool host shutdown failed: {err}"));
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

/// Resolve the configured Observational WebSocket ingest URL from persistent config or
/// the `OMS_OBSERVER_WS_URL` environment variable (`L4`).
pub fn resolve_observer_ws_url(cfg: &OmsNextConfig) -> Option<String> {
    cfg.observer_ws_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            std::env::var("OMS_OBSERVER_WS_URL")
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
}

/// Whether `url` uses the `wss://` scheme, which the observer cannot connect to because it is
/// built without TLS.
pub(crate) fn is_wss_url(url: &str) -> bool {
    url.split_at_checked("wss://".len())
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("wss://"))
}

/// Typed memory status & recall report shared across CLI, doctor, and TUI (`M12`, `L3`).
#[derive(Debug, Clone, Serialize)]
pub struct MemoryInspectionReport {
    pub backend: String,
    pub compiled: bool,
    pub initialized: bool,
    pub scope_label: String,
    pub db_path: Option<String>,
    pub entry_count: u64,
    pub notes_count: u64,
    pub fts_total_count: u64,
    pub hits: Vec<serde_json::Value>,
    pub hint: Option<String>,
}

/// Typed Beads DAG summary report preserving true `stats.ready` counts (`M13`).
#[derive(Debug, Clone, Serialize)]
pub struct BeadsSummaryReport {
    pub compiled: bool,
    pub initialized: bool,
    pub total: usize,
    pub open: usize,
    pub in_progress: usize,
    pub blocked: usize,
    pub closed: usize,
    pub ready_count: usize,
    pub ready_preview: Vec<serde_json::Value>,
    pub hint: Option<String>,
}

/// Typed governed Board store inspection report for `/board` & diagnostics (`M13`).
#[derive(Debug, Clone, Serialize)]
pub struct BoardSummaryReport {
    pub compiled: bool,
    pub initialized: bool,
    pub db_path: String,
    pub halted: bool,
    pub watermark_clock: u64,
    pub active_dibs_count: usize,
    pub thread_count: usize,
    pub post_count: usize,
    pub hint: Option<String>,
}

/// Allocate a fresh unused numeric [`SessionId`] strictly greater than all existing sessions
/// in `store`.
pub fn allocate_next_session_id(store: &SqliteSessionStore) -> OmsResult<SessionId> {
    const PAGE_SIZE: usize = 10_000;
    let mut offset = 0usize;
    let mut max_id = 0u64;
    loop {
        let page = store
            .list_sessions(PAGE_SIZE, offset)
            .map_err(|error| format!("failed listing sessions to allocate ID: {error}"))?;
        let page_len = page.len();
        if let Some(last) = page.last() {
            max_id = max_id.max(last.session_id.as_u64());
        }
        if page_len < PAGE_SIZE {
            break;
        }
        offset = offset.saturating_add(page_len);
    }
    let next = max_id
        .checked_add(1)
        .ok_or_else(|| "exhausted numeric session IDs".to_owned())?;
    Ok(SessionId::new(next))
}

fn format_scope_label(scope: &ExecutionContextScope) -> String {
    match scope {
        ExecutionContextScope::UserGlobal => "user_global".to_owned(),
        ExecutionContextScope::Profile { profile_id } => format!("profile:{profile_id}"),
        ExecutionContextScope::Project {
            project_fingerprint,
            label,
        } => match label
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            Some(lbl) => format!("project:{lbl}"),
            None => format!("project:{}", project_fingerprint.as_hex()),
        },
        ExecutionContextScope::Session {
            session_id,
            branch_id,
        } => format!(
            "session:{}:branch:{}",
            session_id.as_u64(),
            branch_id.as_u64()
        ),
    }
}

#[cfg(feature = "memory-mnemopi")]
struct MnemopiContributionBlobLoader {
    memory: Arc<oms_memory_mnemopi::MnemopiMemorySystem>,
}

#[cfg(feature = "memory-mnemopi")]
impl ContributionBlobLoader for MnemopiContributionBlobLoader {
    fn load_bytes(&self, blob_ref: &BlobRef) -> Result<Vec<u8>, SdkError> {
        self.memory
            .load_contribution_bytes(blob_ref)
            .map_err(SdkError::from)
    }
}

/// Resolves mode-gate static contribution blobs (`blob:mode:*`), memory-backend blobs,
/// and session-scoped SQLite blobs cleanly across all memory/middleware feature combos.
struct CompositeContributionBlobLoader {
    inner: Option<Arc<dyn ContributionBlobLoader>>,
    session_store: SqliteSessionStore,
    session_id: SessionId,
}

impl ContributionBlobLoader for CompositeContributionBlobLoader {
    fn load_bytes(&self, blob_ref: &BlobRef) -> Result<Vec<u8>, SdkError> {
        let raw = blob_ref.as_str();
        if raw.starts_with("blob:mode:plan:") {
            return Ok(
                b"Active mode: PLAN. Only read-only exploration tools are permitted; write and exec tools are denied."
                    .to_vec(),
            );
        }
        if raw.starts_with("blob:mode:prewalk-ready:") {
            return Ok(b"Active mode: PREWALK (checklist ready; ready to transition).".to_vec());
        }
        if raw.starts_with("blob:mode:prewalk:") {
            return Ok(
                b"Active mode: PREWALK. Explore read-only and create a plan checklist before mutating state."
                    .to_vec(),
            );
        }
        if raw.starts_with("blob:mode:goal:") {
            return Ok(
                b"Active mode: GOAL. Execute autonomously until the user's goal and verification criteria are fully satisfied."
                    .to_vec(),
            );
        }

        if let Some(ref inner) = self.inner {
            match inner.load_bytes(blob_ref) {
                Ok(bytes) => return Ok(bytes),
                Err(SdkError::NotFound(_)) => {}
                Err(err) => return Err(err),
            }
        }

        self.session_store
            .load_blob_scoped(blob_ref, &session_blob_scope(self.session_id))
    }
}

/// Construct a bounded-literal [`StreamingLiteralRedactor`] protecting `secret` (safely
/// permitting arbitrarily long JWTs/tokens, and returning an empty redactor when `secret`
/// is shorter than [`MIN_REDACTED_KEY_BYTES`]).
pub fn build_cli_redactor(secret: &str) -> OmsResult<StreamingLiteralRedactor> {
    if secret.len() < MIN_REDACTED_KEY_BYTES {
        return StreamingLiteralRedactor::with_default_limit(Vec::new())
            .map_err(|error| format!("failed to construct empty streaming redactor: {error}"));
    }
    let max_pattern_bytes = secret.len().max(DEFAULT_MAX_PATTERN_BYTES);
    StreamingLiteralRedactor::new(
        vec![ProtectedSecret::new(
            "provider_api_key",
            secret.as_bytes().to_vec(),
            b"[REDACTED]".to_vec(),
        )],
        max_pattern_bytes,
    )
    .map_err(|error| format!("failed to build streaming secret redactor: {error}"))
}

/// Scrub `text` through `redactor`, replacing any registered secret literals with `[REDACTED]`.
pub fn scrub_with_redactor(redactor: &StreamingLiteralRedactor, text: &str) -> String {
    String::from_utf8_lossy(&redactor.redact_bytes(text.as_bytes())).into_owned()
}

/// Assemble and initialize a complete durable [`ActiveRuntimeStack`] from persistent config
/// and launch overrides.
pub async fn build_runtime_stack(
    cfg: &OmsNextConfig,
    opts: &RuntimeLaunchOptions,
    approval_channel: Arc<dyn TrustedApprovalChannel>,
    event_tx: Option<tokio::sync::broadcast::Sender<EngineEvent>>,
    thinking_hook: Option<ThinkingDeltaHook>,
) -> OmsResult<ActiveRuntimeStack> {
    if matches!(opts.session_id, Some(0)) {
        return Err("--session-id must be >= 1".to_owned());
    }
    if matches!(opts.branch_id, Some(0)) {
        return Err("--branch-id must be >= 1".to_owned());
    }
    if opts.require_existing_session && opts.session_id.is_none() {
        return Err("session not found: missing session_id for existing session load".to_owned());
    }

    // 1. Resolve workspace confinement policy ($HOME protection + fail-closed data_dir check).
    let (context_scope, expose_workspace_root) =
        config::resolve_workspace_policy(&opts.workspace, &opts.data_dir, opts.explicit_data_dir)?;

    fs::create_dir_all(&opts.data_dir).map_err(|error| {
        format!(
            "failed to create OMS data directory `{}`: {error}",
            opts.data_dir.display()
        )
    })?;

    // 2. Open durable SQLite WAL session store and context-bound host grant store.
    let session_store = SqliteSessionStore::open(opts.data_dir.join("sessions.sqlite"))
        .map_err(|error| format!("failed to open sessions.sqlite: {error}"))?;
    let grant_store = HostGrantStore::open(opts.data_dir.join("grants.sqlite"))
        .map_err(|error| format!("failed to open grants.sqlite: {error}"))?;
    if expose_workspace_root {
        grant_store
            .assert_outside_project(&opts.workspace)
            .map_err(|error| format!("unsafe grant store inside workspace: {error}"))?;
    }

    let policy_epoch = grant_store
        .current_policy_epoch()
        .map_err(|error| format!("failed reading current policy_epoch: {error}"))?;
    let capability_epoch = grant_store
        .current_capability_epoch()
        .map_err(|error| format!("failed reading current capability_epoch: {error}"))?;
    let epochs = LiveEpochFence::new(LiveEpochs::new(
        LeaseEpoch::initial(),
        policy_epoch,
        capability_epoch,
    ));

    // 3. Configure confined filesystem capability broker (`"workspace"` handle).
    let ws_handle = ResourceHandleId::new("workspace")
        .map_err(|error| format!("invalid workspace handle: {error}"))?;
    let fs_broker = Arc::new(ConfinedFsCapBroker::new(epochs.clone()));
    if expose_workspace_root {
        let workspace_root = BrokeredRoot::open_default(ws_handle.clone(), &opts.workspace)
            .map_err(|error| {
                format!(
                    "failed opening confined workspace root `{}`: {error}",
                    opts.workspace.display()
                )
            })?;
        fs_broker.register_root(workspace_root);
    }

    // 4. Allocate or resume durable `(session_id, branch_id)` (`H21`).
    let (session_id, branch_id, should_recover) = if let Some(explicit_id) = opts.session_id {
        let sid = SessionId::new(explicit_id);
        let existing_header = session_store
            .load_header(sid)
            .await
            .map_err(|error| format!("failed checking session {explicit_id}: {error}"))?;
        if let Some(header) = existing_header {
            let bid = opts
                .branch_id
                .map_or(header.active_branch_id, BranchId::new);
            (sid, bid, true)
        } else {
            if opts.require_existing_session {
                return Err(format!("session not found: {explicit_id}"));
            }
            let bid = opts.branch_id.map_or_else(BranchId::initial, BranchId::new);
            (sid, bid, false)
        }
    } else {
        let sid = allocate_next_session_id(&session_store)?;
        let bid = opts.branch_id.map_or_else(BranchId::initial, BranchId::new);
        (sid, bid, false)
    };

    // 5. Resolve & construct active Slot 1 provider behind scoped credential broker.
    let mode = opts.mode_override.unwrap_or(cfg.mode);
    let effective_agent_dir = opts
        .oms_agent_dir
        .as_deref()
        .or_else(|| cfg.oms_agent_dir.as_deref().map(Path::new));

    let provider_spec = providers::resolve_active_provider_spec_with_effort(
        cfg,
        opts.provider_override.as_deref(),
        opts.model_override.as_deref(),
        opts.endpoint_override.as_deref(),
        opts.thinking_effort_override.as_deref(),
        effective_agent_dir,
    )?;

    let mode_clause = match mode {
        ExecutionModeChoice::Normal => "",
        ExecutionModeChoice::Plan => {
            " Execution mode is PLAN (read-only analysis; do not attempt mutating writes or shell execution)."
        }
        ExecutionModeChoice::Explore => {
            " Execution mode is EXPLORE (read-only reconnaissance; inspect before mutating)."
        }
    };
    let goal_clause = opts
        .goal_override
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map_or_default(|goal| format!("\nActive session goal: {goal}"));
    let system_instructions = if expose_workspace_root {
        format!(
            "You are OMS v2 (oms-next), a formally verified modular Rust coding assistant. Authorized workspace filesystem root_handle is \"{}\"; pass root_handle: \"{}\" when invoking filesystem tools such as read_file or list_dir.{mode_clause}{goal_clause}",
            ws_handle.as_str(),
            ws_handle.as_str()
        )
    } else {
        format!(
            "You are OMS v2 (oms-next), a formally verified modular Rust coding assistant. Direct filesystem tool roots are disabled while launched from $HOME to protect local OMS credentials and grant stores; launch `oms-next` inside a project directory to enable workspace file tools.{mode_clause}{goal_clause}"
        )
    };

    let built_provider = providers::build_provider(
        &provider_spec,
        epochs.clone(),
        session_store.clone(),
        session_id,
        Some(system_instructions.clone()),
        thinking_hook,
        effective_agent_dir,
    )?;

    // 6. Assemble Slot 3 static + dynamic store tools.
    let preset = opts
        .tools_override
        .clone()
        .unwrap_or_else(|| cfg.tool_pack());
    let auth_domain = AuthorizationDomain::new(format!(
        "oms-next:session:{}:branch:{}",
        session_id.as_u64(),
        branch_id.as_u64()
    ))
    .map_err(|error| format!("invalid authorization domain: {error}"))?;

    let store_mgr = StoreManager::new(opts.data_dir.clone(), grant_store);
    let mut assembled = tools::assemble_tools(
        &preset,
        &opts.workspace,
        expose_workspace_root,
        &opts.data_dir,
        &store_mgr,
        &context_scope,
        policy_epoch,
        &auth_domain,
        Arc::clone(&fs_broker),
        &opts.explicit_store_modules,
    )
    .await?;

    // 7. Build SessionCoordinatorConfig with approval policy.
    let engine_id = EngineId::new(u64::from(std::process::id()).max(1));
    let mut coord_cfg = SessionCoordinatorConfig::new(
        engine_id,
        session_id,
        branch_id,
        &built_provider.spec.model_id,
    );
    coord_cfg.context_scope = context_scope;
    coord_cfg.authorization_domain = auth_domain;
    coord_cfg.system_instructions = system_instructions;
    coord_cfg.approval_policy = ApprovalPolicyConfig {
        mode: if opts.yolo {
            ApprovalMode::Yolo
        } else {
            ApprovalMode::Default
        },
        ..ApprovalPolicyConfig::default()
    };

    let effective_approval: Arc<dyn TrustedApprovalChannel> = if opts.auto_approve {
        Arc::new(AutoApproveTrustedChannel)
    } else {
        approval_channel
    };

    // Tighten authority layers to read-only when running in Plan/Explore mode for defense-in-depth.
    let authority_layers = match mode {
        ExecutionModeChoice::Plan | ExecutionModeChoice::Explore => {
            readonly_workspace_authority_layers(&ws_handle)
        }
        ExecutionModeChoice::Normal => {
            tools::build_authority_layers(&ws_handle, &preset, expose_workspace_root)
        }
    };

    let active_descriptors = assembled.registry.descriptors();

    let mut builder =
        SessionCoordinator::builder(coord_cfg, session_store.clone(), built_provider.provider)
            .with_epochs(epochs)
            .with_authority_layers(authority_layers)
            .with_tools(assembled.registry)
            .with_host_caps(fs_broker)
            .with_redactor(built_provider.redactor.clone())
            .with_approval_channel(effective_approval);

    if let Some(tx) = event_tx {
        builder = builder.with_event_sender(tx);
    }

    // 8. Wire Slot 2 Memory backend (`mnemopi`, `local`, or `off`) + composite blob loader.
    let memory_choice = opts.memory_override.unwrap_or(cfg.memory);
    let (inner_blob_loader, memory_label): (Option<Arc<dyn ContributionBlobLoader>>, String) =
        match memory_choice {
            MemoryBackendChoice::Mnemopi => {
                #[cfg(feature = "memory-mnemopi")]
                {
                    let mem = Arc::new(
                        oms_memory_mnemopi::MnemopiMemorySystem::open(
                            opts.data_dir.join("mnemopi.sqlite"),
                        )
                        .map_err(|error| format!("failed opening mnemopi.sqlite: {error}"))?,
                    );
                    let mnemopi_loader: Arc<dyn ContributionBlobLoader> =
                        Arc::new(MnemopiContributionBlobLoader {
                            memory: Arc::clone(&mem),
                        });
                    builder = builder.with_memory(mem as Arc<dyn oms_sdk::MemorySystem>, None);
                    (Some(mnemopi_loader), "mnemopi".to_owned())
                }
                #[cfg(not(feature = "memory-mnemopi"))]
                {
                    let local_mem = Arc::new(
                        LocalMemorySystem::open(opts.data_dir.join("memory.sqlite")).map_err(
                            |error| format!("failed opening fallback memory.sqlite: {error}"),
                        )?,
                    );
                    let local_loader: Arc<dyn ContributionBlobLoader> = Arc::clone(&local_mem) as _;
                    builder =
                        builder.with_memory(local_mem as Arc<dyn oms_sdk::MemorySystem>, None);
                    assembled.skipped_notices.push(format!(
                        "Memory backend `mnemopi` is not compiled in this lean build; fell back to `local` memory.\n{}",
                        crate::modules::format_enable_hint("memory-mnemopi", None)
                    ));
                    (Some(local_loader), "local (mnemopi fallback)".to_owned())
                }
            }
            MemoryBackendChoice::Local => {
                let local_mem = Arc::new(
                    LocalMemorySystem::open(opts.data_dir.join("memory.sqlite"))
                        .map_err(|error| format!("failed opening memory.sqlite: {error}"))?,
                );
                let local_loader: Arc<dyn ContributionBlobLoader> = Arc::clone(&local_mem) as _;
                builder = builder.with_memory(local_mem as Arc<dyn oms_sdk::MemorySystem>, None);
                (Some(local_loader), "local".to_owned())
            }
            MemoryBackendChoice::Off => (None, "off".to_owned()),
        };

    let composite_loader: Arc<dyn ContributionBlobLoader> =
        Arc::new(CompositeContributionBlobLoader {
            inner: inner_blob_loader,
            session_store,
            session_id,
        });
    builder = builder.with_contribution_loader(composite_loader);

    // 9. Wire Slot 2 Companion Trajectory Observer (`observational` or `off`) (`H26`, `L4`).
    let observer_choice = opts.observer_override.unwrap_or(cfg.observer);
    #[cfg(feature = "observer-observational")]
    let mut observer_handle: Option<Arc<oms_observer_observational::ObservationalObserver>> = None;
    let observer_label: String = match observer_choice {
        ObserverChoice::Observational => {
            #[cfg(feature = "observer-observational")]
            {
                let configured_ws = resolve_observer_ws_url(cfg);
                if configured_ws.as_deref().is_some_and(is_wss_url) {
                    assembled.skipped_notices.push(
                        "Trajectory observer is off: its address uses `wss://`, which is not supported. Use a `ws://` address in `observer_ws_url` or `OMS_OBSERVER_WS_URL`."
                            .to_owned(),
                    );
                    "off (wss:// not supported)".to_owned()
                } else {
                    let username = std::env::var("USER")
                        .or_else(|_| std::env::var("LOGNAME"))
                        .unwrap_or_else(|_| "user".to_owned());
                    let (obs_cfg, label) = match configured_ws {
                        Some(ws_url) => (
                            oms_observer_observational::ObserverConfig {
                                ws_url: ws_url.clone(),
                                max_outbox_frames: 1_024,
                                username_to_mask: username,
                                initial_backoff_ms: 500,
                                max_backoff_ms: 30_000,
                            },
                            format!("observational ({ws_url})"),
                        ),
                        None => (
                            oms_observer_observational::ObserverConfig {
                                ws_url: "ws://127.0.0.1:0/local-outbox".to_owned(),
                                max_outbox_frames: 512,
                                username_to_mask: username,
                                initial_backoff_ms: 60_000,
                                max_backoff_ms: 300_000,
                            },
                            "observational (local-outbox)".to_owned(),
                        ),
                    };
                    let observer = Arc::new(
                        oms_observer_observational::ObservationalObserver::start_with_options(
                            obs_cfg,
                            oms_observer_observational::OverflowPolicy::DropOldest,
                            format!("oms-next-session-{}", session_id.as_u64()),
                        ),
                    );
                    observer_handle = Some(Arc::clone(&observer));
                    builder =
                        builder.with_observer(observer as Arc<dyn oms_sdk::TrajectoryObserver>);
                    label
                }
            }
            #[cfg(not(feature = "observer-observational"))]
            {
                assembled.skipped_notices.push(format!(
                    "Trajectory observer `observational` is not compiled in this lean build.\n{}",
                    crate::modules::format_enable_hint("observer-observational", None)
                ));
                "off (not compiled)".to_owned()
            }
        }
        ObserverChoice::Off => "off".to_owned(),
    };

    // 10. Wire Slot 5 ModeGateMiddleware when `middleware-core` is compiled.
    #[cfg(feature = "middleware-core")]
    {
        use oms_contracts::{
            ArtifactDigest, ModuleId, ModuleIdentity, ModuleTransport, PublisherId,
            StoreTrustRootId,
        };
        use oms_memory_local::{PromptPlanner, PromptPlannerConfig};
        use oms_middleware_core::{AgentMode, ModeGateMiddleware};

        let agent_mode = match mode {
            ExecutionModeChoice::Normal => AgentMode::Normal,
            ExecutionModeChoice::Plan => AgentMode::Plan,
            ExecutionModeChoice::Explore => AgentMode::Prewalk,
        };
        let mw_module_id = ModuleId::new("oms/middleware-core")
            .map_err(|error| format!("invalid middleware module_id: {error}"))?;
        let mw_identity = ModuleIdentity {
            store_trust_root_id: StoreTrustRootId::new("local-builtin")
                .map_err(|error| format!("invalid middleware trust root: {error}"))?,
            publisher_id: PublisherId::new("oms-dev")
                .map_err(|error| format!("invalid middleware publisher: {error}"))?,
            module_id: mw_module_id.clone(),
            version: semver::Version::new(0, 1, 0),
            target_triple: oms_store::current_target_triple(),
            transport: ModuleTransport::StaticRust,
            artifact_digest: ArtifactDigest::sha256_of(b"oms/middleware-core:0.1.0"),
        };

        let gate = ModeGateMiddleware::new(agent_mode, mw_identity);
        for desc in &active_descriptors {
            gate.register_tool_descriptor(desc);
        }

        let mut planner_cfg = PromptPlannerConfig::default();
        planner_cfg.trusted_system_modules.insert(mw_module_id);
        builder = builder
            .with_planner(PromptPlanner::new(planner_cfg))
            .with_middleware(Arc::new(gate) as Arc<dyn oms_sdk::Middleware>);
    }
    #[cfg(not(feature = "middleware-core"))]
    {
        let _ = &active_descriptors;
        if mode != ExecutionModeChoice::Normal {
            assembled.skipped_notices.push(format!(
                "Mode `{}` enforced via read-only authority layers (enable `middleware-core` for full ModeGateMiddleware).\n{}",
                mode.as_str(),
                crate::modules::format_enable_hint("middleware-core", None)
            ));
        }
    }

    // 11. Create or recover durable SessionCoordinator.
    let coordinator = if should_recover {
        match builder.recover_session(true).await {
            Ok((coord, _report)) => coord,
            Err(err) => {
                #[cfg(feature = "observer-observational")]
                if let Some(obs) = observer_handle.take() {
                    obs.shutdown(std::time::Duration::from_secs(2)).await;
                }
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "best-effort cleanup; the session error below is the one to report"
                )]
                let _ = assembled.host.shutdown_all().await;
                return Err(format!(
                    "failed to recover session {}: {}",
                    session_id.as_u64(),
                    scrub_with_redactor(&built_provider.redactor, &err.to_string())
                ));
            }
        }
    } else {
        match builder.create_session().await {
            Ok(coord) => coord,
            Err(err) => {
                #[cfg(feature = "observer-observational")]
                if let Some(obs) = observer_handle.take() {
                    obs.shutdown(std::time::Duration::from_secs(2)).await;
                }
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "best-effort cleanup; the session error below is the one to report"
                )]
                let _ = assembled.host.shutdown_all().await;
                return Err(format!(
                    "failed to create session {}: {}",
                    session_id.as_u64(),
                    scrub_with_redactor(&built_provider.redactor, &err.to_string())
                ));
            }
        }
    };

    Ok(ActiveRuntimeStack {
        coordinator,
        tool_host: assembled.host,
        #[cfg(feature = "observer-observational")]
        observer_handle,
        provider_spec: built_provider.spec,
        redactor: built_provider.redactor,
        active_tool_ids: assembled.active_tool_ids,
        skipped_notices: assembled.skipped_notices,
        memory_label,
        observer_label,
        mode,
        session_id,
        branch_id,
        workspace: opts.workspace.clone(),
        data_dir: opts.data_dir.clone(),
    })
}

/// Inspect persistent memory status and optionally execute a bounded recall query
/// strictly scoped to `scope` (`M12`, `L3`).
pub fn query_memory_status_and_recall(
    data_dir: &Path,
    choice: MemoryBackendChoice,
    scope: &ExecutionContextScope,
    query: Option<&str>,
    limit: usize,
) -> OmsResult<MemoryInspectionReport> {
    let bounded_limit = limit.clamp(1, 100);
    let trimmed_query = query.map(str::trim).filter(|text| !text.is_empty());
    let scope_label = format_scope_label(scope);

    match choice {
        MemoryBackendChoice::Off => Ok(MemoryInspectionReport {
            backend: "off".to_owned(),
            compiled: true,
            initialized: false,
            scope_label,
            db_path: None,
            entry_count: 0,
            notes_count: 0,
            fts_total_count: 0,
            hits: Vec::new(),
            hint: None,
        }),
        MemoryBackendChoice::Mnemopi => {
            let db_path = data_dir.join("mnemopi.sqlite");
            let db_path_str = db_path.display().to_string();
            #[cfg(feature = "memory-mnemopi")]
            {
                if !db_path.is_file() {
                    return Ok(MemoryInspectionReport {
                        backend: "mnemopi".to_owned(),
                        compiled: true,
                        initialized: false,
                        scope_label,
                        db_path: Some(db_path_str),
                        entry_count: 0,
                        notes_count: 0,
                        fts_total_count: 0,
                        hits: Vec::new(),
                        hint: None,
                    });
                }

                let mem = oms_memory_mnemopi::MnemopiMemorySystem::open(&db_path)
                    .map_err(|error| format!("failed opening `{}`: {error}", db_path.display()))?;
                let fts_total =
                    u64::try_from(mem.fts_total_count().unwrap_or(0)).unwrap_or(u64::MAX);
                let counts = mem.scope_counts(scope).unwrap_or_default();
                let entry_count = u64::try_from(
                    counts
                        .working_memory
                        .saturating_add(counts.episodic_memory)
                        .saturating_add(counts.facts)
                        .saturating_add(counts.triples),
                )
                .unwrap_or(u64::MAX);

                let hits: Vec<serde_json::Value> = if let Some(recall_query) = trimmed_query {
                    let opts = oms_memory_mnemopi::RecallOptions {
                        top_k: bounded_limit,
                        ..oms_memory_mnemopi::RecallOptions::default()
                    };
                    let recall_hits = mem
                        .recall(scope, recall_query, &opts)
                        .map_err(|error| format!("mnemopi recall failed: {error}"))?;
                    recall_hits
                        .into_iter()
                        .map(|hit| {
                            json!({
                                "id": hit.episode.id,
                                "scope_key": hit.episode.scope_key,
                                "score": hit.score,
                                "content": hit.episode.content,
                                "tier": hit.episode.tier,
                                "belief_status": hit.belief_status,
                            })
                        })
                        .collect()
                } else {
                    Vec::new()
                };

                Ok(MemoryInspectionReport {
                    backend: "mnemopi".to_owned(),
                    compiled: true,
                    initialized: true,
                    scope_label,
                    db_path: Some(db_path_str),
                    entry_count,
                    notes_count: 0,
                    fts_total_count: fts_total,
                    hits,
                    hint: None,
                })
            }
            #[cfg(not(feature = "memory-mnemopi"))]
            {
                Ok(MemoryInspectionReport {
                    backend: "mnemopi".to_owned(),
                    compiled: false,
                    initialized: db_path.is_file(),
                    scope_label,
                    db_path: Some(db_path_str),
                    entry_count: 0,
                    notes_count: 0,
                    fts_total_count: 0,
                    hits: Vec::new(),
                    hint: Some(crate::modules::format_enable_hint("memory-mnemopi", None)),
                })
            }
        }
        MemoryBackendChoice::Local => {
            let db_path = data_dir.join("memory.sqlite");
            let db_path_str = db_path.display().to_string();
            if !db_path.is_file() {
                return Ok(MemoryInspectionReport {
                    backend: "local".to_owned(),
                    compiled: true,
                    initialized: false,
                    scope_label,
                    db_path: Some(db_path_str),
                    entry_count: 0,
                    notes_count: 0,
                    fts_total_count: 0,
                    hits: Vec::new(),
                    hint: None,
                });
            }

            let mem = LocalMemorySystem::open(&db_path)
                .map_err(|error| format!("failed opening `{}`: {error}", db_path.display()))?;
            let notes = mem
                .list_notes(scope)
                .map_err(|error| format!("failed listing local memory notes: {error}"))?;
            let total = u64::try_from(notes.len()).unwrap_or(u64::MAX);

            let needle = trimmed_query.map(str::to_ascii_lowercase);
            let hits: Vec<serde_json::Value> = notes
                .into_iter()
                .filter(|note| match &needle {
                    Some(wanted) => {
                        note.key.to_ascii_lowercase().contains(wanted)
                            || note.content.to_ascii_lowercase().contains(wanted)
                    }
                    None => true,
                })
                .take(bounded_limit)
                .map(|note| {
                    json!({
                        "key": note.key,
                        "content": note.content,
                        "priority": note.priority,
                        "updated_at_unix_ms": note.updated_at_unix_ms,
                    })
                })
                .collect();

            Ok(MemoryInspectionReport {
                backend: "local".to_owned(),
                compiled: true,
                initialized: true,
                scope_label,
                db_path: Some(db_path_str),
                entry_count: total,
                notes_count: total,
                fts_total_count: 0,
                hits,
                hint: None,
            })
        }
    }
}

/// Inspect the native Verus-verified Beads issue DAG summary for `workspace` (`M13`).
///
/// Always reports true total counts from `repo.stats()` (never confusing the 10-item
/// `ready_preview` slice with `ready_count`).
pub fn inspect_beads_summary(workspace: &Path) -> OmsResult<BeadsSummaryReport> {
    let db_path = workspace.join(".beads").join("oms-beads.sqlite");
    #[cfg(feature = "tool-board")]
    {
        if !db_path.is_file() {
            return Ok(BeadsSummaryReport {
                compiled: true,
                initialized: false,
                total: 0,
                open: 0,
                in_progress: 0,
                blocked: 0,
                closed: 0,
                ready_count: 0,
                ready_preview: Vec::new(),
                hint: Some(format!(
                    "No Beads database found at `{}`; create an issue with the `beads` tool to initialize.",
                    db_path.display()
                )),
            });
        }

        let repo = oms_tool_board::BeadsRepository::open(workspace).map_err(|error| {
            format!(
                "failed opening Beads repository in `{}`: {error}",
                workspace.display()
            )
        })?;
        let stats = repo
            .stats()
            .map_err(|error| format!("failed computing Beads stats: {error}"))?;
        let ready = repo
            .ready(10, 0)
            .map_err(|error| format!("failed listing ready beads: {error}"))?;
        let ready_preview: Vec<serde_json::Value> = ready
            .into_iter()
            .filter_map(|issue| serde_json::to_value(issue).ok())
            .collect();

        Ok(BeadsSummaryReport {
            compiled: true,
            initialized: true,
            total: stats.total,
            open: stats.open,
            in_progress: stats.in_progress,
            blocked: stats.blocked,
            closed: stats.closed,
            ready_count: stats.ready,
            ready_preview,
            hint: None,
        })
    }
    #[cfg(not(feature = "tool-board"))]
    {
        Ok(BeadsSummaryReport {
            compiled: false,
            initialized: db_path.is_file(),
            total: 0,
            open: 0,
            in_progress: 0,
            blocked: 0,
            closed: 0,
            ready_count: 0,
            ready_preview: Vec::new(),
            hint: Some(crate::modules::format_enable_hint(
                "tool-board",
                Some("oms/tool-board"),
            )),
        })
    }
}

/// Inspect the governed multi-agent Board store (`<data_dir>/board.sqlite`) (`M13`).
pub fn inspect_board_summary(data_dir: &Path) -> OmsResult<BoardSummaryReport> {
    let db_path = data_dir.join("board.sqlite");
    let db_path_str = db_path.display().to_string();
    #[cfg(feature = "tool-board")]
    {
        const PAGE_SIZE: usize = 200;

        if !db_path.is_file() {
            return Ok(BoardSummaryReport {
                compiled: true,
                initialized: false,
                db_path: db_path_str,
                halted: false,
                watermark_clock: 0,
                active_dibs_count: 0,
                thread_count: 0,
                post_count: 0,
                hint: Some(format!(
                    "No governed Board database found at `{}`; invoke the `board` tool to initialize.",
                    db_path.display()
                )),
            });
        }

        let store = oms_tool_board::BoardStore::open_path(&db_path).map_err(|error| {
            format!(
                "failed opening Board store `{}`: {error}",
                db_path.display()
            )
        })?;
        let turf = store
            .turf(None)
            .map_err(|error| format!("failed reading Board governance turf state: {error}"))?;
        let watermark_clock = turf.watermark;
        let halted = turf.halts.iter().any(|halt| halt.active);
        let active_dibs_count = turf.locks.iter().filter(|lock| !lock.stale).count();

        let mut thread_count = 0usize;
        let mut post_count = 0usize;
        let mut offset = 0usize;
        loop {
            let page = store
                .threads(None, PAGE_SIZE, offset)
                .map_err(|error| format!("failed listing Board threads: {error}"))?;
            let page_len = page.len();
            thread_count = thread_count.saturating_add(page_len);
            for thread in page {
                post_count = post_count
                    .saturating_add(usize::try_from(thread.post_count).unwrap_or(usize::MAX));
            }
            if page_len < PAGE_SIZE {
                break;
            }
            offset = offset.saturating_add(page_len);
        }

        Ok(BoardSummaryReport {
            compiled: true,
            initialized: true,
            db_path: db_path_str,
            halted,
            watermark_clock,
            active_dibs_count,
            thread_count,
            post_count,
            hint: None,
        })
    }
    #[cfg(not(feature = "tool-board"))]
    {
        Ok(BoardSummaryReport {
            compiled: false,
            initialized: db_path.is_file(),
            db_path: db_path_str,
            halted: false,
            watermark_clock: 0,
            active_dibs_count: 0,
            thread_count: 0,
            post_count: 0,
            hint: Some(crate::modules::format_enable_hint(
                "tool-board",
                Some("oms/tool-board"),
            )),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_redactor_handles_long_secrets_and_empty_secret() {
        let empty = build_cli_redactor("").expect("empty secret redactor");
        assert_eq!(scrub_with_redactor(&empty, "plain text"), "plain text");
        let short = build_cli_redactor("localxx").expect("short secret redactor");
        assert_eq!(scrub_with_redactor(&short, "src/localxx"), "src/localxx");

        let long_secret = format!("sk-{}", "x".repeat(320));
        let redactor = build_cli_redactor(&long_secret).expect("long secret redactor");
        let scrubbed = scrub_with_redactor(&redactor, &format!("err: {long_secret} leaked"));
        assert_eq!(scrubbed, "err: [REDACTED] leaked");
        assert!(!scrubbed.contains(&long_secret));
    }

    #[test]
    fn wss_scheme_is_detected_in_any_letter_case() {
        assert!(is_wss_url("wss://example.com"));
        assert!(is_wss_url("WsS://example.com"));
        assert!(!is_wss_url("ws://example.com/wss://"));
        assert!(!is_wss_url("wss"));
    }

    #[cfg(all(feature = "observer-observational", feature = "provider-ollama"))]
    #[tokio::test]
    async fn wss_observer_address_leaves_the_observer_off_with_a_notice() {
        let dir = std::env::temp_dir().join(format!("oms-next-wss-{}", std::process::id()));
        let workspace = dir.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let cfg = OmsNextConfig {
            observer_ws_url: Some("wss://127.0.0.1:1".to_owned()),
            ..OmsNextConfig::default()
        };
        let opts = RuntimeLaunchOptions {
            workspace,
            data_dir: dir.join("data"),
            explicit_data_dir: true,
            session_id: None,
            branch_id: None,
            require_existing_session: false,
            provider_override: Some("ollama".to_owned()),
            model_override: Some("test-model".to_owned()),
            endpoint_override: Some("http://127.0.0.1:1".to_owned()),
            thinking_effort_override: None,
            tools_override: Some(ToolPackPreset::None),
            memory_override: Some(MemoryBackendChoice::Off),
            observer_override: Some(ObserverChoice::Observational),
            mode_override: None,
            goal_override: None,
            auto_approve: false,
            yolo: false,
            explicit_store_modules: Vec::new(),
            oms_agent_dir: None,
        };

        let mut stack =
            build_runtime_stack(&cfg, &opts, Arc::new(AutoApproveTrustedChannel), None, None)
                .await
                .unwrap();

        assert_eq!(stack.observer_label, "off (wss:// not supported)");
        assert!(stack.observer_handle.is_none());
        assert!(
            stack
                .skipped_notices
                .iter()
                .any(|notice| notice.contains("`wss://`") && notice.contains("`ws://`")),
            "{:?}",
            stack.skipped_notices
        );
        stack.shutdown_gracefully().await.unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }
}
