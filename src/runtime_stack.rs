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

use crate::config::{
    self, ExecutionModeChoice, MemoryBackendChoice, ObserverChoice, OmsNextConfig, OmsResult,
    ToolPackPreset,
};
use crate::providers::{self, ResolvedProviderSpec, ThinkingDeltaHook};
use crate::tools;
use oms_contracts::{
    AuthorizationDomain, BlobRef, BranchId, EngineEvent, EngineId, ExecutionContextScope,
    LeaseEpoch, ResourceHandleId, SessionId,
};
use oms_kernel::ApprovalMode;
use oms_memory_local::LocalMemorySystem;
use oms_runtime::{
    readonly_workspace_authority_layers, ApprovalPolicyConfig, AutoApproveTrustedChannel,
    ContributionBlobLoader, SessionCoordinator, SessionCoordinatorConfig, ToolHost,
};
use oms_sdk::{SdkError, SessionStore, TrustedApprovalChannel};
use oms_security_runtime::{
    BrokeredRoot, ConfinedFsCapBroker, LiveEpochFence, LiveEpochs, ProtectedSecret,
    StreamingLiteralRedactor, DEFAULT_MAX_PATTERN_BYTES,
};
use oms_storage_sqlite::{session_blob_scope, SqliteSessionStore};
use oms_store::{HostGrantStore, StoreManager};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Options controlling how [`build_runtime_stack`] constructs or resumes a durable session.
#[derive(Debug, Clone)]
pub struct RuntimeLaunchOptions {
    pub workspace: PathBuf,
    pub data_dir: PathBuf,
    pub explicit_data_dir: bool,
    pub session_id: Option<u64>,
    pub provider_override: Option<String>,
    pub model_override: Option<String>,
    pub endpoint_override: Option<String>,
    pub tools_override: Option<ToolPackPreset>,
    pub memory_override: Option<MemoryBackendChoice>,
    pub observer_override: Option<ObserverChoice>,
    pub mode_override: Option<ExecutionModeChoice>,
    pub auto_approve: bool,
    pub yolo: bool,
    pub explicit_store_modules: Vec<String>,
    pub oms_agent_dir: Option<PathBuf>,
}

/// Live wired runtime stack ready for CLI, TUI, or ACP turn execution.
pub struct ActiveRuntimeStack {
    pub coordinator: SessionCoordinator,
    pub tool_host: ToolHost,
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
            return Ok(
                b"Active mode: PREWALK (checklist ready; ready to transition).".to_vec(),
            );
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
/// is empty).
pub fn build_cli_redactor(secret: &str) -> OmsResult<StreamingLiteralRedactor> {
    if secret.is_empty() {
        return StreamingLiteralRedactor::with_default_limit(Vec::new())
            .map_err(|e| format!("failed to construct empty streaming redactor: {e}"));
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
    .map_err(|e| format!("failed to build streaming secret redactor: {e}"))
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

    // 1. Resolve workspace confinement policy ($HOME protection + fail-closed data_dir check).
    let (context_scope, expose_workspace_root) =
        config::resolve_workspace_policy(&opts.workspace, &opts.data_dir, opts.explicit_data_dir)?;

    fs::create_dir_all(&opts.data_dir).map_err(|e| {
        format!(
            "failed to create OMS data directory `{}`: {e}",
            opts.data_dir.display()
        )
    })?;

    // 2. Open durable SQLite WAL session store and context-bound host grant store.
    let session_store = SqliteSessionStore::open(opts.data_dir.join("sessions.sqlite"))
        .map_err(|e| format!("failed to open sessions.sqlite: {e}"))?;
    let grant_store = HostGrantStore::open(opts.data_dir.join("grants.sqlite"))
        .map_err(|e| format!("failed to open grants.sqlite: {e}"))?;
    if expose_workspace_root {
        grant_store
            .assert_outside_project(&opts.workspace)
            .map_err(|e| format!("unsafe grant store inside workspace: {e}"))?;
    }

    let policy_epoch = grant_store
        .current_policy_epoch()
        .map_err(|e| format!("failed reading current policy_epoch: {e}"))?;
    let capability_epoch = grant_store
        .current_capability_epoch()
        .map_err(|e| format!("failed reading current capability_epoch: {e}"))?;
    let epochs = LiveEpochFence::new(LiveEpochs::new(
        LeaseEpoch::initial(),
        policy_epoch,
        capability_epoch,
    ));

    // 3. Configure confined filesystem capability broker (`"workspace"` handle).
    let ws_handle = ResourceHandleId::new("workspace")
        .map_err(|e| format!("invalid workspace handle: {e}"))?;
    let fs_broker = Arc::new(ConfinedFsCapBroker::new(epochs.clone()));
    if expose_workspace_root {
        let workspace_root = BrokeredRoot::open_default(ws_handle.clone(), &opts.workspace)
            .map_err(|e| {
                format!(
                    "failed opening confined workspace root `{}`: {e}",
                    opts.workspace.display()
                )
            })?;
        fs_broker.register_root(workspace_root);
    }

    // 4. Allocate or resume durable `(session_id, branch_id)`.
    let branch_id = BranchId::initial();
    let (session_id, should_recover) = match opts.session_id {
        Some(explicit_id) => {
            let sid = SessionId::new(explicit_id);
            let exists = session_store
                .load_header(sid)
                .await
                .map_err(|e| format!("failed checking session {explicit_id}: {e}"))?
                .is_some();
            (sid, exists)
        }
        None => {
            let mut candidate = 1u64;
            loop {
                let sid = SessionId::new(candidate);
                let exists = session_store
                    .load_header(sid)
                    .await
                    .map_err(|e| format!("failed checking session {candidate}: {e}"))?
                    .is_some();
                if !exists {
                    break (sid, false);
                }
                candidate = candidate
                    .checked_add(1)
                    .ok_or_else(|| "exhausted numeric session IDs".to_owned())?;
            }
        }
    };

    // 5. Resolve & construct active Slot 1 provider behind scoped credential broker.
    let mode = opts.mode_override.unwrap_or(cfg.mode);
    let effective_agent_dir = opts
        .oms_agent_dir
        .as_deref()
        .or_else(|| cfg.oms_agent_dir.as_deref().map(Path::new));

    let provider_spec = providers::resolve_active_provider_spec(
        cfg,
        opts.provider_override.as_deref(),
        opts.model_override.as_deref(),
        opts.endpoint_override.as_deref(),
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
    let system_instructions = if expose_workspace_root {
        format!(
            "You are OMS v2 (oms-next), a formally verified modular Rust coding assistant. Authorized workspace filesystem root_handle is \"{}\"; pass root_handle: \"{}\" when invoking filesystem tools such as read_file or list_dir.{mode_clause}",
            ws_handle.as_str(),
            ws_handle.as_str()
        )
    } else {
        format!(
            "You are OMS v2 (oms-next), a formally verified modular Rust coding assistant. Direct filesystem tool roots are disabled while launched from $HOME to protect local OMS credentials and grant stores; launch `oms-next` inside a project directory to enable workspace file tools.{mode_clause}"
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
    .map_err(|e| format!("invalid authorization domain: {e}"))?;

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
                        .map_err(|e| format!("failed opening mnemopi.sqlite: {e}"))?,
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
                        LocalMemorySystem::open(opts.data_dir.join("memory.sqlite"))
                            .map_err(|e| format!("failed opening fallback memory.sqlite: {e}"))?,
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
                        .map_err(|e| format!("failed opening memory.sqlite: {e}"))?,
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

    // 9. Wire Slot 2 Companion Trajectory Observer (`observational` or `off`).
    let observer_choice = opts.observer_override.unwrap_or(cfg.observer);
    let observer_label: String = match observer_choice {
        ObserverChoice::Observational => {
            #[cfg(feature = "observer-observational")]
            {
                let configured_ws = cfg
                    .observer_ws_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .or_else(|| {
                        std::env::var("OMS_OBSERVER_WS_URL")
                            .ok()
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty())
                    });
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
                let observer = oms_observer_observational::ObservationalObserver::start_with_options(
                    obs_cfg,
                    oms_observer_observational::OverflowPolicy::DropOldest,
                    format!("oms-next-session-{}", session_id.as_u64()),
                );
                builder = builder.with_observer(Arc::new(observer) as Arc<dyn oms_sdk::TrajectoryObserver>);
                label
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
            .map_err(|e| format!("invalid middleware module_id: {e}"))?;
        let mw_identity = ModuleIdentity {
            store_trust_root_id: StoreTrustRootId::new("local-builtin")
                .map_err(|e| format!("invalid middleware trust root: {e}"))?,
            publisher_id: PublisherId::new("oms-dev")
                .map_err(|e| format!("invalid middleware publisher: {e}"))?,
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

/// Inspect persistent memory status and optionally execute a bounded recall query.
pub fn query_memory_status_and_recall(
    data_dir: &Path,
    choice: MemoryBackendChoice,
    query: Option<&str>,
    limit: usize,
) -> OmsResult<serde_json::Value> {
    let bounded_limit = limit.clamp(1, 100);
    let trimmed_query = query.map(str::trim).filter(|s| !s.is_empty());

    match choice {
        MemoryBackendChoice::Off => Ok(json!({
            "backend": "off",
            "compiled": true,
            "initialized": false,
            "query": trimmed_query,
            "results": [],
        })),
        MemoryBackendChoice::Mnemopi => {
            let db_path = data_dir.join("mnemopi.sqlite");
            #[cfg(feature = "memory-mnemopi")]
            {
                if !db_path.is_file() {
                    return Ok(json!({
                        "backend": "mnemopi",
                        "compiled": true,
                        "initialized": false,
                        "db_path": db_path,
                        "fts_total_count": 0,
                        "query": trimmed_query,
                        "results": [],
                    }));
                }

                let mem = oms_memory_mnemopi::MnemopiMemorySystem::open(&db_path)
                    .map_err(|e| format!("failed opening `{}`: {e}", db_path.display()))?;
                let fts_total = mem.fts_total_count().unwrap_or(0);
                let user_counts = mem
                    .scope_counts(&ExecutionContextScope::UserGlobal)
                    .unwrap_or_default();

                let results: Vec<serde_json::Value> = if let Some(q) = trimmed_query {
                    let opts = oms_memory_mnemopi::RecallOptions {
                        top_k: bounded_limit,
                        ..oms_memory_mnemopi::RecallOptions::default()
                    };
                    let hits = mem
                        .recall(&ExecutionContextScope::UserGlobal, q, &opts)
                        .map_err(|e| format!("mnemopi recall failed: {e}"))?;
                    hits.into_iter()
                        .map(|h| {
                            json!({
                                "id": h.episode.id,
                                "scope_key": h.episode.scope_key,
                                "score": h.score,
                                "content": h.episode.content,
                                "tier": h.episode.tier,
                                "belief_status": h.belief_status,
                            })
                        })
                        .collect()
                } else {
                    Vec::new()
                };

                Ok(json!({
                    "backend": "mnemopi",
                    "compiled": true,
                    "initialized": true,
                    "db_path": db_path,
                    "fts_total_count": fts_total,
                    "user_global_counts": user_counts,
                    "query": trimmed_query,
                    "results": results,
                }))
            }
            #[cfg(not(feature = "memory-mnemopi"))]
            {
                Ok(json!({
                    "backend": "mnemopi",
                    "compiled": false,
                    "initialized": db_path.is_file(),
                    "db_path": db_path,
                    "query": trimmed_query,
                    "limit": bounded_limit,
                    "hint": crate::modules::format_enable_hint("memory-mnemopi", None),
                    "results": [],
                }))
            }
        }
        MemoryBackendChoice::Local => {
            let db_path = data_dir.join("memory.sqlite");
            if !db_path.is_file() {
                return Ok(json!({
                    "backend": "local",
                    "compiled": true,
                    "initialized": false,
                    "db_path": db_path,
                    "notes_count": 0,
                    "query": trimmed_query,
                    "results": [],
                }));
            }

            let mem = LocalMemorySystem::open(&db_path)
                .map_err(|e| format!("failed opening `{}`: {e}", db_path.display()))?;
            let notes = mem
                .list_notes(&ExecutionContextScope::UserGlobal)
                .map_err(|e| format!("failed listing local memory notes: {e}"))?;
            let total = notes.len();

            let needle = trimmed_query.map(|q| q.to_ascii_lowercase());
            let results: Vec<serde_json::Value> = notes
                .into_iter()
                .filter(|n| match &needle {
                    Some(q) => {
                        n.key.to_ascii_lowercase().contains(q)
                            || n.content.to_ascii_lowercase().contains(q)
                    }
                    None => true,
                })
                .take(bounded_limit)
                .map(|n| {
                    json!({
                        "key": n.key,
                        "content": n.content,
                        "priority": n.priority,
                        "updated_at_unix_ms": n.updated_at_unix_ms,
                    })
                })
                .collect();

            Ok(json!({
                "backend": "local",
                "compiled": true,
                "initialized": true,
                "db_path": db_path,
                "notes_count": total,
                "query": trimmed_query,
                "results": results,
            }))
        }
    }
}

/// Inspect the native Verus-verified Beads issue DAG summary for `workspace`.
pub fn inspect_beads_summary(workspace: &Path) -> OmsResult<serde_json::Value> {
    let db_path = workspace.join(".beads").join("oms-beads.sqlite");
    #[cfg(feature = "tool-board")]
    {
        if !db_path.is_file() {
            return Ok(json!({
                "compiled": true,
                "initialized": false,
                "workspace": workspace,
                "db_path": db_path,
            }));
        }

        let repo = oms_tool_board::BeadsRepository::open(workspace)
            .map_err(|e| format!("failed opening Beads repository in `{}`: {e}", workspace.display()))?;
        let stats = repo
            .stats()
            .map_err(|e| format!("failed computing Beads stats: {e}"))?;
        let in_progress = repo
            .list(Some(oms_tool_board::BeadsIssueStatus::InProgress), 10, 0)
            .map_err(|e| format!("failed listing in-progress beads: {e}"))?;
        let ready = repo
            .ready(10, 0)
            .map_err(|e| format!("failed listing ready beads: {e}"))?;

        Ok(json!({
            "compiled": true,
            "initialized": true,
            "workspace": workspace,
            "db_path": db_path,
            "stats": stats,
            "in_progress": in_progress,
            "ready": ready,
        }))
    }
    #[cfg(not(feature = "tool-board"))]
    {
        Ok(json!({
            "compiled": false,
            "initialized": db_path.is_file(),
            "workspace": workspace,
            "db_path": db_path,
            "hint": crate::modules::format_enable_hint("tool-board", Some("oms/tool-board")),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_redactor_handles_long_secrets_and_empty_secret() {
        let empty = build_cli_redactor("").expect("empty secret redactor");
        assert_eq!(scrub_with_redactor(&empty, "plain text"), "plain text");

        let long_secret = format!("sk-{}", "x".repeat(320));
        let redactor = build_cli_redactor(&long_secret).expect("long secret redactor");
        let scrubbed = scrub_with_redactor(&redactor, &format!("err: {long_secret} leaked"));
        assert_eq!(scrubbed, "err: [REDACTED] leaked");
        assert!(!scrubbed.contains(&long_secret));
    }
}
