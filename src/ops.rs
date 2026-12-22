//! Operational subcommand handlers for `oms-next`:
//! - Single durable turn execution (`run`)
//! - Signed module store management (`store init-dev|publish-dev|grant|install|verify|profile`)
//! - SQLite WAL session management & Verus-verified 2PC moves (`session list|import-v3|export-v4|import-v4|move|recover-move`)
//! - Per-user coordination daemon (`daemon serve|ping`)
//! - Deterministic custom static profile builder (`build`)

#![forbid(unsafe_code)]
#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "command line output"
)]

mod terminal_text;

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use ed25519_dalek::SigningKey;
use oms_contracts::{
    BranchId, EngineEvent, EngineId, ExecutionContextScope, LeaseEpoch, ModuleManifest, SessionId,
    StoreTrustRootId, TokenUsage,
};
use oms_daemon::{DaemonClient, DaemonServer, DaemonServices};
use oms_move_kernel::{MoveTxId, NodeId};
use oms_profile_builder::{
    AssembleOptions, ProfileSpec, TCB_OPT_IN_SCHEMA_VERSION, TcbOptInManifest,
    assemble_profile_bundle,
};
use oms_runtime::{AutoApproveTrustedChannel, DenyAllApprovalChannel};
use oms_sdk::{SessionStore, TrustedApprovalChannel};
use oms_storage_sqlite::{
    MoveRecoveryOutcome, SqliteSessionStore, TwoPhaseMoveCoordinator,
    execute_two_phase_session_move, recover_two_phase_session_move,
};
use oms_store::{
    HostGrantStore, STORE_INDEX_FILENAME, STORE_INDEX_SIG_FILENAME, StoreConfig, StoreKeypair,
    StoreManager, TrustedStoreRoot, TufBootstrapRoot, TufRemoteClient, TufRemoteStoreConfig,
    current_target_triple, execution_context_key, package_module_tar_gz, project_context_scope,
    sign_local_store, write_packaged_artifact_to_store,
};
use serde::Serialize;

use self::terminal_text::{TerminalTextFilter, clean_terminal_text, escape_json_controls};
use crate::{
    config::{OmsNextConfig, OmsResult, write_file_atomic_mode},
    providers::ThinkingDeltaHook,
    runtime_stack::{RuntimeLaunchOptions, build_runtime_stack, scrub_with_redactor},
};

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn print_json<T: Serialize>(value: &T) -> OmsResult<()> {
    let serialized = serde_json::to_string_pretty(value)
        .map_err(|error| format!("failed to serialize JSON output: {error}"))?;
    println!("{}", escape_json_controls(&serialized));
    Ok(())
}

fn parse_context_scope(raw: &str) -> OmsResult<(ExecutionContextScope, Option<PathBuf>)> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("user") || trimmed.eq_ignore_ascii_case("user_global") {
        return Ok((ExecutionContextScope::UserGlobal, None));
    }
    if let Some(path_str) = trimmed.strip_prefix("project:") {
        if path_str.trim().is_empty() {
            return Err("invalid --context `project:` (path must not be empty)".to_owned());
        }
        let path = PathBuf::from(path_str);
        let scope = project_context_scope(&path);
        return Ok((scope, Some(path)));
    }
    if let Some(profile_id) = trimmed.strip_prefix("profile:") {
        if profile_id.trim().is_empty() {
            return Err("invalid --context `profile:` (profile_id must not be empty)".to_owned());
        }
        return Ok((
            ExecutionContextScope::Profile {
                profile_id: profile_id.trim().to_owned(),
            },
            None,
        ));
    }
    if let Some(rest) = trimmed.strip_prefix("session:") {
        let Some((sid_str, bid_str)) = rest.split_once(':') else {
            return Err(
                "invalid --context `session:...` (expected `session:<session_id>:<branch_id>`)"
                    .to_owned(),
            );
        };
        let sid: u64 = sid_str
            .parse()
            .map_err(|error| format!("invalid session_id `{sid_str}`: {error}"))?;
        let bid: u64 = bid_str
            .parse()
            .map_err(|error| format!("invalid branch_id `{bid_str}`: {error}"))?;
        if sid == 0 || bid == 0 {
            return Err("session_id and branch_id must be >= 1".to_owned());
        }
        return Ok((
            ExecutionContextScope::Session {
                session_id: SessionId::new(sid),
                branch_id: BranchId::new(bid),
            },
            None,
        ));
    }
    Err(format!(
        "unsupported --context `{raw}` (expected `user`, `project:/path`, `profile:<id>`, or `session:<sid>:<bid>`)"
    ))
}

// ============================================================================
// Single Durable Turn Execution (`oms-next run`)
// ============================================================================

#[derive(Debug, Serialize)]
struct RunTurnOutput {
    session_id: u64,
    branch_id: u64,
    provider: String,
    model: String,
    final_text: String,
    finish_reason: String,
    steps_executed: usize,
    usage: TokenUsage,
    active_tools: Vec<String>,
}

#[derive(Debug, Default)]
struct EventStreamStats {
    streamed_bytes: usize,
    lagged: bool,
    dropped_events: u64,
    streamed_text: String,
    reasoning_text: String,
    ended_with_newline: bool,
}

/// Print the text that `filter` still holds at the end of a message.
fn finish_streamed_text(filter: &mut TerminalTextFilter, stats: &mut EventStreamStats) {
    let rest = filter.finish();
    if !rest.is_empty() {
        print!("{rest}");
        stats.ended_with_newline = rest.ends_with('\n');
    }
}

/// Print notices about skipped modules to stderr, so that stdout stays pure JSON or protocol.
pub(crate) fn print_notices(notices: &[String]) {
    let mut stderr = std::io::stderr().lock();
    for notice in notices {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a closed stderr must not end the session"
        )]
        let _ = writeln!(stderr, "note: {}", clean_terminal_text(notice));
    }
}

/// Execute a single durable turn via `build_runtime_stack`, streaming live text deltas to stdout.
pub async fn run_single_turn(
    cfg: &OmsNextConfig,
    opts: RuntimeLaunchOptions,
    prompt: &str,
    json_out: bool,
) -> OmsResult<()> {
    let thinking_buf: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let thinking_acc = Arc::clone(&thinking_buf);
    let thinking_hook: ThinkingDeltaHook = Arc::new(move |delta: &str| {
        if delta.is_empty() {
            return;
        }
        if let Ok(mut guard) = thinking_acc.lock() {
            guard.push_str(delta);
        }
    });

    let approval_channel: Arc<dyn TrustedApprovalChannel> = if opts.auto_approve || opts.yolo {
        Arc::new(AutoApproveTrustedChannel)
    } else {
        Arc::new(DenyAllApprovalChannel::default())
    };

    let mut stack = build_runtime_stack(cfg, &opts, approval_channel, None, Some(thinking_hook))
        .await
        .map_err(|error| clean_terminal_text(&error))?;
    print_notices(&stack.skipped_notices);

    let mut event_rx = stack.coordinator.subscribe_events();
    let stream_human = !json_out;
    let event_task = tokio::spawn(async move {
        let mut stats = EventStreamStats::default();
        let mut text_filter = TerminalTextFilter::default();
        loop {
            match event_rx.recv().await {
                Ok(EngineEvent::AssistantTextDelta { delta, .. }) => {
                    if stream_human && !delta.is_empty() {
                        let clean = text_filter.push(&delta);
                        print!("{clean}");
                        #[expect(
                            clippy::let_underscore_must_use,
                            reason = "best-effort flush of live streamed text"
                        )]
                        let _ = std::io::stdout().flush();
                        stats.streamed_bytes = stats.streamed_bytes.saturating_add(delta.len());
                        stats.streamed_text.push_str(&delta);
                        if !clean.is_empty() {
                            stats.ended_with_newline = clean.ends_with('\n');
                        }
                    }
                }
                Ok(EngineEvent::AssistantReasoningDelta { delta, .. }) => {
                    if !delta.is_empty() {
                        stats.reasoning_text.push_str(&delta);
                    }
                }
                Ok(EngineEvent::ToolCallStatus {
                    logical_call_id,
                    tool_name,
                    state,
                    ..
                }) => {
                    // The message before a tool call is complete.
                    finish_streamed_text(&mut text_filter, &mut stats);
                    if stream_human {
                        eprintln!(
                            "[tool #{}: {} -> {:?}]",
                            logical_call_id.as_u64(),
                            clean_terminal_text(&tool_name),
                            state
                        );
                    }
                }
                Ok(EngineEvent::ToolProgress(upd)) => {
                    if stream_human {
                        eprintln!(
                            "[tool #{} progress] {}",
                            upd.logical_call_id.as_u64(),
                            clean_terminal_text(&upd.message)
                        );
                    }
                }
                Ok(EngineEvent::ToolCallFinished { result, .. }) => {
                    if stream_human {
                        eprintln!(
                            "[tool #{} ({}) finished]",
                            result.logical_call_id.as_u64(),
                            clean_terminal_text(&result.tool_name)
                        );
                    }
                }
                Ok(EngineEvent::TurnFailed { code, message, .. }) => {
                    finish_streamed_text(&mut text_filter, &mut stats);
                    if stream_human {
                        if stats.streamed_bytes > 0 && !stats.ended_with_newline {
                            println!();
                            stats.ended_with_newline = true;
                        }
                        eprintln!(
                            "[turn_failed:{}] {}",
                            clean_terminal_text(&code),
                            clean_terminal_text(&message)
                        );
                    }
                }
                Ok(EngineEvent::Warning { code, message }) => {
                    if stream_human {
                        eprintln!(
                            "[warning:{}] {}",
                            clean_terminal_text(&code),
                            clean_terminal_text(&message)
                        );
                    }
                }
                Ok(EngineEvent::Error { code, message }) => {
                    if stream_human {
                        eprintln!(
                            "[error:{}] {}",
                            clean_terminal_text(&code),
                            clean_terminal_text(&message)
                        );
                    }
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    stats.lagged = true;
                    stats.dropped_events = stats.dropped_events.saturating_add(skipped);
                    if stream_human {
                        eprintln!(
                            "[warning:event_stream_lagged] dropped {skipped} event(s); final output will be reconciled"
                        );
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
        finish_streamed_text(&mut text_filter, &mut stats);
        if stream_human && stats.streamed_bytes > 0 && !stats.ended_with_newline {
            println!();
        }
        stats
    });

    let turn_res = stack.coordinator.run_turn(prompt).await;
    let shutdown_res = stack.shutdown_gracefully().await;

    let session_id = stack.session_id.as_u64();
    let branch_id = stack.branch_id.as_u64();
    let provider_name = stack.provider_spec.provider_id.clone();
    let model_id = stack.provider_spec.model_id.clone();
    let active_tools = stack.active_tool_ids.clone();
    let redactor = stack.redactor.clone();

    drop(stack);
    let stream_stats = event_task.await.unwrap_or_default();

    if let Err(err) = shutdown_res {
        let scrubbed = scrub_with_redactor(&redactor, &err);
        eprintln!("[warning:shutdown] {}", clean_terminal_text(&scrubbed));
    }

    let summary = turn_res.map_err(|error| {
        let raw = format!("turn execution failed: {error}");
        clean_terminal_text(&scrub_with_redactor(&redactor, &raw))
    })?;

    let final_text = scrub_with_redactor(&redactor, &summary.final_text);
    let thinking_summary = {
        let event_reasoning = scrub_with_redactor(&redactor, stream_stats.reasoning_text.trim());
        if event_reasoning.is_empty() {
            thinking_buf
                .lock()
                .ok()
                .map(|raw| scrub_with_redactor(&redactor, raw.trim()))
                .filter(|text| !text.is_empty())
        } else {
            Some(event_reasoning)
        }
    };

    if json_out {
        let out = RunTurnOutput {
            session_id,
            branch_id,
            provider: provider_name,
            model: model_id,
            final_text,
            finish_reason: format!("{:?}", summary.finish_reason),
            steps_executed: summary.steps_executed,
            usage: summary.usage,
            active_tools,
        };
        print_json(&out)?;
    } else {
        if stream_stats.streamed_bytes == 0 {
            if !final_text.is_empty() {
                println!("{}", clean_terminal_text(&final_text));
            }
        } else if stream_stats.lagged
            && !final_text.is_empty()
            && final_text != stream_stats.streamed_text
        {
            eprintln!(
                "[warning:stream_reconciled] event stream lagged ({} dropped; streamed {} of {} bytes); emitting reconciled final output:",
                stream_stats.dropped_events,
                stream_stats.streamed_bytes,
                final_text.len()
            );
            println!("{}", clean_terminal_text(&final_text));
        }
        if let Some(thought) = thinking_summary.as_deref().map(clean_terminal_text) {
            let preview: String = thought.chars().take(400).collect();
            let suffix = if thought.chars().count() > 400 {
                "…"
            } else {
                ""
            };
            eprintln!("[thinking] {preview}{suffix}");
        }
    }

    Ok(())
}

// ============================================================================
// Signed Module Store Operations (`oms-next store ...`)
// ============================================================================

#[derive(Debug, Serialize)]
struct InitDevOutput {
    trust_root_id: String,
    store_dir: PathBuf,
    secret_key_path: PathBuf,
    public_key_path: PathBuf,
    public_key_hex: String,
    index_path: PathBuf,
    signature_path: PathBuf,
    signature_hex: String,
}

#[derive(Debug, Serialize)]
struct PublishDevOutput {
    trust_root_id: String,
    module_id: String,
    publisher_id: String,
    version: String,
    target_triple: String,
    artifact_digest: String,
    manifest_sha256: String,
    archive_rel_path: String,
    entrypoint_rel_path: String,
    total_targets_in_index: usize,
    signature_hex: String,
}

#[derive(Debug, Serialize)]
struct GrantOutput {
    grant_id: String,
    module_id: String,
    version: String,
    target_triple: String,
    artifact_digest: String,
    trust_root_id: String,
    context_key: String,
    policy_epoch: u64,
    capability_epoch: u64,
    granted_capabilities_count: usize,
}

#[derive(Debug, Serialize)]
struct InstallOutput {
    module_id: String,
    version: String,
    target_triple: String,
    trust_root_id: String,
    artifact_digest: String,
    activated: bool,
    generation_dir: PathBuf,
    entrypoint_path: PathBuf,
    discovered_tools: Vec<String>,
    grant_authorized: bool,
}

pub fn run_store_init_dev(
    store_dir: &Path,
    key_out: &Path,
    pubkey_out: &Path,
    trust_root: &str,
    json_out: bool,
) -> OmsResult<()> {
    let trust_root_id = StoreTrustRootId::new(trust_root.trim())
        .map_err(|error| format!("invalid --trust-root: {error}"))?;

    let keypair = StoreKeypair::generate();
    let secret_hex = keypair.secret_key_hex();
    let pubkey_hex = keypair.public_key_hex();

    let decoded_pub = hex::decode(&pubkey_hex)
        .map_err(|error| format!("internal error decoding generated public key hex: {error}"))?;
    if decoded_pub.len() != 32 {
        return Err("internal error: generated Ed25519 public key was not 32 bytes".to_owned());
    }

    write_file_atomic_mode(key_out, format!("{secret_hex}\n").as_bytes(), 0o600)?;
    write_file_atomic_mode(pubkey_out, format!("{pubkey_hex}\n").as_bytes(), 0o644)?;

    let (trusted_root, _index, sig_hex) = sign_local_store(
        store_dir,
        trust_root_id.clone(),
        &keypair,
        Vec::new(),
        now_unix_secs(),
    )
    .map_err(|error| format!("failed to initialize signed local store: {error}"))?;

    let out = InitDevOutput {
        trust_root_id: trust_root_id.as_str().to_owned(),
        store_dir: store_dir.to_path_buf(),
        secret_key_path: key_out.to_path_buf(),
        public_key_path: pubkey_out.to_path_buf(),
        public_key_hex: pubkey_hex,
        index_path: trusted_root.index_path(),
        signature_path: trusted_root.signature_path(),
        signature_hex: sig_hex,
    };

    if json_out {
        print_json(&out)?;
    } else {
        println!("Initialized signed dev store:");
        println!("  trust_root : {}", out.trust_root_id);
        println!("  store_dir  : {}", out.store_dir.display());
        println!(
            "  secret_key : {} (mode 0600)",
            out.secret_key_path.display()
        );
        println!("  public_key : {}", out.public_key_path.display());
        println!("  pubkey_hex : {}", out.public_key_hex);
        println!("  index_path : {}", out.index_path.display());
        println!("  sig_path   : {}", out.signature_path.display());
    }
    Ok(())
}

pub fn run_store_publish_dev(
    store_dir: &Path,
    key_file: &Path,
    trust_root: &str,
    manifest_path: &Path,
    binary_path: &Path,
    json_out: bool,
) -> OmsResult<()> {
    let trust_root_id = StoreTrustRootId::new(trust_root.trim())
        .map_err(|error| format!("invalid --trust-root: {error}"))?;

    let secret_hex = fs::read_to_string(key_file).map_err(|error| {
        format!(
            "failed to read --key-file `{}`: {error}",
            key_file.display()
        )
    })?;
    let keypair = StoreKeypair::from_secret_hex(&secret_hex).map_err(|error| {
        format!(
            "invalid Ed25519 secret key in `{}`: {error}",
            key_file.display()
        )
    })?;

    let manifest_toml = fs::read_to_string(manifest_path).map_err(|error| {
        format!(
            "failed to read --manifest `{}`: {error}",
            manifest_path.display()
        )
    })?;
    let manifest = ModuleManifest::from_toml_str(&manifest_toml).map_err(|error| {
        format!(
            "invalid module manifest `{}`: {error}",
            manifest_path.display()
        )
    })?;

    let binary_bytes = fs::read(binary_path).map_err(|error| {
        format!(
            "failed to read --binary `{}`: {error}",
            binary_path.display()
        )
    })?;

    // Keep the verified targets of an existing index. When only one of the two files is left,
    // verification fails here, so the index is not replaced by an empty one.
    let mut targets = if store_dir.join(STORE_INDEX_FILENAME).exists()
        || store_dir.join(STORE_INDEX_SIG_FILENAME).exists()
    {
        let existing_root = TrustedStoreRoot::new(
            trust_root_id.clone(),
            keypair.public_key_hex(),
            store_dir.to_path_buf(),
        )
        .map_err(|error| format!("failed to construct trust root for existing store: {error}"))?;
        let verified = existing_root.load_verified_index().map_err(|error| {
            format!("existing store index failed verification before publish: {error}")
        })?;
        verified.index.targets
    } else {
        Vec::new()
    };

    let packaged = package_module_tar_gz(&manifest, &binary_bytes, &[])
        .map_err(|error| format!("failed to package module archive: {error}"))?;
    let target = write_packaged_artifact_to_store(store_dir, &trust_root_id, &packaged)
        .map_err(|error| format!("failed to write packaged artifact into store: {error}"))?;

    targets.retain(|existing| {
        !(existing.module_id == target.module_id
            && existing.version == target.version
            && existing.target_triple == target.target_triple)
    });
    targets.push(target.clone());

    let (_trusted_root, signed_index, sig_hex) = sign_local_store(
        store_dir,
        trust_root_id.clone(),
        &keypair,
        targets,
        now_unix_secs(),
    )
    .map_err(|error| format!("failed to sign updated store index: {error}"))?;

    let out = PublishDevOutput {
        trust_root_id: trust_root_id.as_str().to_owned(),
        module_id: target.module_id.as_str().to_owned(),
        publisher_id: target.publisher_id.as_str().to_owned(),
        version: target.version.to_string(),
        target_triple: target.target_triple.as_str().to_owned(),
        artifact_digest: target.artifact_digest.as_hex().to_owned(),
        manifest_sha256: target.manifest_sha256.as_hex().to_owned(),
        archive_rel_path: target.archive_rel_path.as_str().to_owned(),
        entrypoint_rel_path: target.entrypoint_rel_path.as_str().to_owned(),
        total_targets_in_index: signed_index.targets.len(),
        signature_hex: sig_hex,
    };

    if json_out {
        print_json(&out)?;
    } else {
        println!("Published signed module artifact:");
        println!("  module_id       : {}@{}", out.module_id, out.version);
        println!("  publisher_id    : {}", out.publisher_id);
        println!("  trust_root      : {}", out.trust_root_id);
        println!("  target_triple   : {}", out.target_triple);
        println!("  artifact_sha256 : {}", out.artifact_digest);
        println!("  manifest_sha256 : {}", out.manifest_sha256);
        println!("  archive_path    : {}", out.archive_rel_path);
        println!("  targets_signed  : {}", out.total_targets_in_index);
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "public entry point taking one parameter per command line option"
)]
pub async fn run_store_grant(
    data_dir: &Path,
    store_root: Option<&str>,
    pubkey: Option<&str>,
    repo_url: Option<&str>,
    bootstrap_root: Option<&Path>,
    offline: bool,
    trust_root: &str,
    module: &str,
    version: Option<&str>,
    context_raw: &str,
    json_out: bool,
) -> OmsResult<()> {
    let trust_root_id = StoreTrustRootId::new(trust_root.trim())
        .map_err(|error| format!("invalid --trust-root: {error}"))?;
    let (context, project_path) = parse_context_scope(context_raw)?;

    let grant_store = HostGrantStore::open(data_dir.join("grants.sqlite"))
        .map_err(|error| format!("failed to open HostGrantStore: {error}"))?;
    if let Some(ref proj) = project_path {
        grant_store
            .assert_outside_project(proj)
            .map_err(|error| format!("unsafe grant store location: {error}"))?;
    }

    let host_target = current_target_triple();
    let target = match (store_root, pubkey, repo_url, bootstrap_root) {
        (Some(store_root), Some(pubkey), None, None) => {
            let store_cfg = StoreConfig::from_source(
                trust_root_id,
                pubkey.trim().to_owned(),
                store_root.trim(),
            );
            let trusted_root = store_cfg
                .admit_phase1()
                .map_err(|error| format!("store rejected by Phase 1 policy: {error}"))?;
            let verified_index = trusted_root
                .load_verified_index()
                .map_err(|error| format!("failed to verify store index: {error}"))?;
            verified_index
                .index
                .resolve_target(module, version, &host_target)
                .map_err(|error| format!("failed to resolve module `{module}` in store: {error}"))?
                .clone()
        }
        (None, None, Some(repo_url), Some(bootstrap_path)) => {
            let now = now_unix_secs();
            let bootstrap = TufBootstrapRoot::from_path(trust_root_id.clone(), bootstrap_path, now)
                .map_err(|error| format!("failed to load TUF --bootstrap-root: {error}"))?;
            let tuf_cfg = TufRemoteStoreConfig::new(trust_root_id, repo_url.trim(), bootstrap)
                .map_err(|error| format!("invalid TUF remote configuration: {error}"))?
                .with_offline(offline);
            let store_mgr = StoreManager::new(data_dir.to_path_buf(), grant_store.clone());
            let tuf_state = store_mgr
                .open_tuf_state_store()
                .map_err(|error| format!("failed to open TufStateStore: {error}"))?;
            if let Some(ref proj) = project_path {
                tuf_state
                    .assert_outside_project(proj)
                    .map_err(|error| format!("unsafe TUF state store location: {error}"))?;
            }
            let client = TufRemoteClient::new(tuf_cfg, tuf_state)
                .map_err(|error| format!("failed to initialize TUF client: {error}"))?;
            let catalog = client
                .sync_verified_targets_at(now)
                .await
                .map_err(|error| format!("failed to verify TUF remote metadata: {error}"))?;
            catalog
                .targets
                .signed
                .resolve_target(module, version, &host_target)
                .map_err(|error| {
                    format!("failed to resolve module `{module}` in TUF targets: {error}")
                })?
                .clone()
        }
        _ => {
            return Err(
                "specify either (--store-root <DIR> --pubkey <HEX>) for a local signed store or (--repo-url <URL> --bootstrap-root <ROOT_JSON>) for a TUF remote repository"
                    .to_owned(),
            );
        }
    };

    let policy_epoch = grant_store
        .current_policy_epoch()
        .map_err(|error| format!("failed to read current policy_epoch: {error}"))?;
    let identity = target.module_identity();
    let record = grant_store
        .grant(
            &identity,
            &context,
            target.requested_capabilities.clone(),
            policy_epoch,
            None,
        )
        .map_err(|error| format!("failed to persist local host grant: {error}"))?;

    let out = GrantOutput {
        grant_id: record.grant_id,
        module_id: identity.module_id.as_str().to_owned(),
        version: identity.version.to_string(),
        target_triple: identity.target_triple.as_str().to_owned(),
        artifact_digest: identity.artifact_digest.as_hex().to_owned(),
        trust_root_id: identity.store_trust_root_id.as_str().to_owned(),
        context_key: execution_context_key(&context),
        policy_epoch: record.policy_epoch.as_u64(),
        capability_epoch: record.capability_epoch.as_u64(),
        granted_capabilities_count: record.capabilities.len(),
    };

    if json_out {
        print_json(&out)?;
    } else {
        println!("Recorded context-bound host grant:");
        println!("  grant_id         : {}", out.grant_id);
        println!("  module           : {}@{}", out.module_id, out.version);
        println!("  artifact_sha256  : {}", out.artifact_digest);
        println!("  context_key      : {}", out.context_key);
        println!("  policy_epoch     : {}", out.policy_epoch);
        println!("  capability_epoch : {}", out.capability_epoch);
        println!("  capabilities     : {}", out.granted_capabilities_count);
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "public entry point taking one parameter per command line option"
)]
pub async fn run_store_install(
    module_id: &str,
    data_dir: &Path,
    store_root: &str,
    pubkey: &str,
    trust_root: &str,
    version: Option<&str>,
    context_raw: &str,
    allow_ungranted: bool,
    json_out: bool,
) -> OmsResult<()> {
    let trust_root_id = StoreTrustRootId::new(trust_root.trim())
        .map_err(|error| format!("invalid --trust-root: {error}"))?;
    let (context, project_path) = parse_context_scope(context_raw)?;

    let store_cfg =
        StoreConfig::from_source(trust_root_id, pubkey.trim().to_owned(), store_root.trim());

    let grant_store = HostGrantStore::open(data_dir.join("grants.sqlite"))
        .map_err(|error| format!("failed to open HostGrantStore: {error}"))?;
    if let Some(ref proj) = project_path {
        grant_store
            .assert_outside_project(proj)
            .map_err(|error| format!("unsafe grant store location: {error}"))?;
    }
    let policy_epoch = grant_store
        .current_policy_epoch()
        .map_err(|error| format!("failed to read current policy_epoch: {error}"))?;

    let store_mgr = StoreManager::new(data_dir.to_path_buf(), grant_store);
    let installed = store_mgr
        .install_from_store_config(
            &store_cfg,
            module_id,
            version,
            &context,
            policy_epoch,
            allow_ungranted,
        )
        .await
        .map_err(|error| format!("module install failed: {error}"))?;

    let discovered_tools: Vec<String> = installed
        .discovered_tools
        .iter()
        .map(|tool| tool.tool_id.clone())
        .collect();

    let out = InstallOutput {
        module_id: installed.identity.module_id.as_str().to_owned(),
        version: installed.identity.version.to_string(),
        target_triple: installed.identity.target_triple.as_str().to_owned(),
        trust_root_id: installed.identity.store_trust_root_id.as_str().to_owned(),
        artifact_digest: installed.identity.artifact_digest.as_hex().to_owned(),
        activated: installed.activated,
        generation_dir: installed.generation_dir,
        entrypoint_path: installed.entrypoint_path,
        discovered_tools,
        grant_authorized: installed.grant_check.is_authorized(),
    };

    if json_out {
        print_json(&out)?;
    } else {
        println!("Installed confined module:");
        println!("  module           : {}@{}", out.module_id, out.version);
        println!("  trust_root       : {}", out.trust_root_id);
        println!("  artifact_sha256  : {}", out.artifact_digest);
        println!("  activated        : {}", out.activated);
        println!("  generation_dir   : {}", out.generation_dir.display());
        println!("  entrypoint       : {}", out.entrypoint_path.display());
        println!("  discovered_tools : [{}]", out.discovered_tools.join(", "));
    }
    Ok(())
}

pub fn run_store_verify(
    module_id: &str,
    data_dir: &Path,
    context_raw: &str,
    json_out: bool,
) -> OmsResult<()> {
    let (context, _project_path) = parse_context_scope(context_raw)?;
    let grant_store = HostGrantStore::open(data_dir.join("grants.sqlite"))
        .map_err(|error| format!("failed to open HostGrantStore: {error}"))?;
    let store_mgr = StoreManager::new(data_dir.to_path_buf(), grant_store);

    let report = store_mgr
        .verify_installed(module_id, &context)
        .map_err(|error| format!("verification failed for `{module_id}`: {error}"))?;

    if !report.grant_check.is_authorized() {
        if json_out {
            print_json(&report)?;
        }
        return Err(format!(
            "module `{module_id}` integrity passed but is NOT authorized in context `{}`: {:?}",
            execution_context_key(&context),
            report.grant_check
        ));
    }

    if json_out {
        print_json(&report)?;
    } else {
        let tools: Vec<&str> = report
            .discovered_tools
            .iter()
            .map(|tool| tool.tool_id.as_str())
            .collect();
        println!("Verified installed module:");
        println!(
            "  module           : {}@{}",
            report.identity.module_id, report.identity.version
        );
        println!(
            "  trust_root       : {}",
            report.identity.store_trust_root_id
        );
        println!(
            "  artifact_sha256  : {}",
            report.identity.artifact_digest.as_hex()
        );
        println!("  verified_files   : {}", report.verified_file_count);
        println!("  lockfile_ok      : {}", report.lockfile_verified);
        println!("  grant_authorized : true");
        println!("  discovered_tools : [{}]", tools.join(", "));
    }
    Ok(())
}

pub fn run_profile_show(data_dir: &Path, context_raw: &str, json_out: bool) -> OmsResult<()> {
    let (context, _project_path) = parse_context_scope(context_raw)?;
    let grant_store = HostGrantStore::open(data_dir.join("grants.sqlite"))
        .map_err(|error| format!("failed to open HostGrantStore: {error}"))?;
    let store_mgr = StoreManager::new(data_dir.to_path_buf(), grant_store);

    let summary = store_mgr
        .show_profile(&context)
        .map_err(|error| format!("failed to inspect profile: {error}"))?;

    if json_out {
        print_json(&summary)?;
    } else {
        println!("OMS Store Profile Summary:");
        println!("  context_key      : {}", summary.context_key);
        println!("  data_root        : {}", summary.data_root.display());
        println!("  lockfile         : {}", summary.lockfile_path.display());
        println!("  policy_epoch     : {}", summary.policy_epoch.as_u64());
        println!("  capability_epoch : {}", summary.capability_epoch.as_u64());
        println!("  active_modules   : {}", summary.active_modules.len());
        for module in &summary.active_modules {
            let tools: Vec<&str> = module
                .discovered_tools
                .iter()
                .map(|tool| tool.tool_id.as_str())
                .collect();
            let digest_hex = module.identity.artifact_digest.as_hex();
            let digest_short = digest_hex.get(..16).unwrap_or(digest_hex);
            println!(
                "    - {}@{} (trust_root={}, digest={}..., authorized={}, tools=[{}])",
                module.identity.module_id,
                module.identity.version,
                module.identity.store_trust_root_id,
                digest_short,
                module.grant_check.is_authorized(),
                tools.join(", ")
            );
        }
        println!("  context_grants   : {}", summary.context_grants.len());
    }
    Ok(())
}

// ============================================================================
// Session Operations (`oms-next session ...`)
// ============================================================================

#[derive(Debug, Serialize)]
struct SessionListItem {
    session_id: u64,
    active_branch_id: u64,
    revision: u64,
    lease_epoch: u64,
    move_state: String,
    context_key: String,
    title: Option<String>,
    message_count: u64,
    created_at_unix_ms: u64,
    updated_at_unix_ms: u64,
}

#[derive(Debug, Serialize)]
struct SessionExportV4Output {
    session_id: u64,
    out_path: Option<PathBuf>,
    bytes_written: usize,
    line_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    jsonl_v4: Option<String>,
}

#[derive(Debug, Serialize)]
struct SessionImportV4Output {
    session_id: u64,
    active_branch_id: u64,
    revision: u64,
    lease_holder: u64,
    lease_epoch: u64,
    context_key: String,
    schema_version: String,
}

#[derive(Debug, Serialize)]
struct SessionMoveOutput {
    tx_id: u64,
    session_id: u64,
    source_node_id: u64,
    dest_node_id: u64,
    committed_revision: u64,
    snapshot_digest_hex: String,
    source_final_epoch: u64,
    staged_dest_prepare_epoch: u64,
    dest_active_epoch: u64,
    dest_lease_holder: u64,
    coordinator_decision: String,
    source_move_state: String,
    dest_move_state: String,
}

#[derive(Debug, Serialize)]
struct SessionRecoverMoveOutput {
    tx_id: u64,
    outcome: &'static str,
    session_id: u64,
    revision: u64,
    active_lease_holder: u64,
    active_lease_epoch: u64,
    snapshot_digest_hex: Option<String>,
    source_move_state: String,
    dest_move_state: Option<String>,
}

pub async fn run_session_list(
    data_dir: &Path,
    limit: usize,
    offset: usize,
    json_out: bool,
) -> OmsResult<()> {
    let db_path = data_dir.join("sessions.sqlite");
    let mut items = Vec::new();

    if db_path.is_file() {
        let store = SqliteSessionStore::open(&db_path)
            .map_err(|error| format!("failed to open `{}`: {error}", db_path.display()))?;
        let listed = store.list_sessions(limit, offset).map_err(|error| {
            format!(
                "failed listing sessions in `{}`: {error}",
                db_path.display()
            )
        })?;
        for row in listed {
            let sid = row.session_id;
            let title = store.get_title(sid).ok().flatten();
            let context_key = store.load_header(sid).await.ok().flatten().map_or_else(
                || "unknown".to_owned(),
                |header| execution_context_key(&header.context_scope),
            );
            items.push(SessionListItem {
                session_id: sid.as_u64(),
                active_branch_id: row.active_branch_id.as_u64(),
                revision: row.revision,
                lease_epoch: row.lease_epoch.as_u64(),
                move_state: row.move_state,
                context_key,
                title,
                message_count: row.message_count,
                created_at_unix_ms: row.created_at_unix_ms,
                updated_at_unix_ms: row.updated_at_unix_ms,
            });
        }
    }

    if json_out {
        print_json(&items)?;
    } else {
        println!("OMS Sessions in {} ({}):", db_path.display(), items.len());
        if items.is_empty() {
            println!("  (no sessions found)");
        } else {
            for item in &items {
                let title_str = item
                    .title
                    .as_deref()
                    .filter(|title| !title.trim().is_empty())
                    .map_or_default(|title| format!(" — {title}"));
                println!(
                    "  #{}  branch={}  rev={}  msgs={}  state={}  context={}{}",
                    item.session_id,
                    item.active_branch_id,
                    item.revision,
                    item.message_count,
                    item.move_state,
                    item.context_key,
                    title_str
                );
            }
        }
    }
    Ok(())
}

pub fn run_session_import_v3(
    data_dir: &Path,
    jsonl: &Path,
    session_id: u64,
    json_out: bool,
) -> OmsResult<()> {
    if session_id == 0 {
        return Err("--session-id must be >= 1".to_owned());
    }
    fs::create_dir_all(data_dir).map_err(|error| {
        format!(
            "failed to create --data-dir `{}`: {error}",
            data_dir.display()
        )
    })?;

    let jsonl_text = fs::read_to_string(jsonl)
        .map_err(|error| format!("failed to read --jsonl `{}`: {error}", jsonl.display()))?;
    let store = SqliteSessionStore::open(data_dir.join("sessions.sqlite"))
        .map_err(|error| format!("failed to open sessions.sqlite: {error}"))?;

    let writer_id = EngineId::new(u64::from(std::process::id()).max(1));
    let report = store
        .import_jsonl_v3(
            &jsonl_text,
            SessionId::new(session_id),
            writer_id,
            LeaseEpoch::initial(),
        )
        .map_err(|error| format!("JSONL v3 import failed: {error}"))?;

    if json_out {
        print_json(&report)?;
    } else {
        println!("Imported legacy JSONL v3 session:");
        println!(
            "  session_id        : {}",
            report.header.session_id.as_u64()
        );
        println!("  legacy_session_id : {}", report.legacy_session_id);
        println!("  legacy_cwd        : {}", report.legacy_cwd);
        if let Some(ref title) = report.title {
            println!("  title             : {title}");
        }
        println!("  imported_messages : {}", report.imported_message_count);
        println!("  paired_tool_calls : {}", report.paired_tool_call_count);
    }
    Ok(())
}

pub fn run_session_export_v4(
    data_dir: &Path,
    session_id: u64,
    out_path: Option<&Path>,
    json_out: bool,
) -> OmsResult<()> {
    if session_id == 0 {
        return Err("--session-id must be >= 1".to_owned());
    }
    let store = SqliteSessionStore::open(data_dir.join("sessions.sqlite"))
        .map_err(|error| format!("failed to open sessions.sqlite: {error}"))?;
    let exported = store
        .export_jsonl_v4(SessionId::new(session_id))
        .map_err(|error| format!("JSONL v4 export failed: {error}"))?;
    let line_count = exported.lines().count();

    if let Some(path) = out_path {
        write_file_atomic_mode(path, exported.as_bytes(), 0o600)?;
        let out = SessionExportV4Output {
            session_id,
            out_path: Some(path.to_path_buf()),
            bytes_written: exported.len(),
            line_count,
            jsonl_v4: None,
        };
        if json_out {
            print_json(&out)?;
        } else {
            println!("Exported OMS v2 JSONL v4 session:");
            println!("  session_id    : {}", out.session_id);
            println!("  out_path      : {}", path.display());
            println!("  bytes_written : {}", out.bytes_written);
            println!("  line_count    : {}", out.line_count);
        }
    } else if json_out {
        let out = SessionExportV4Output {
            session_id,
            out_path: None,
            bytes_written: exported.len(),
            line_count,
            jsonl_v4: Some(exported),
        };
        print_json(&out)?;
    } else {
        print!("{exported}");
        std::io::stdout()
            .flush()
            .map_err(|error| format!("failed to flush JSONL v4 export to stdout: {error}"))?;
    }
    Ok(())
}

pub fn run_session_import_v4(data_dir: &Path, jsonl: &Path, json_out: bool) -> OmsResult<()> {
    fs::create_dir_all(data_dir).map_err(|error| {
        format!(
            "failed to create --data-dir `{}`: {error}",
            data_dir.display()
        )
    })?;
    let jsonl_v4 = fs::read_to_string(jsonl)
        .map_err(|error| format!("failed to read --jsonl `{}`: {error}", jsonl.display()))?;
    let store = SqliteSessionStore::open(data_dir.join("sessions.sqlite"))
        .map_err(|error| format!("failed to open sessions.sqlite: {error}"))?;

    let writer_id = EngineId::new(u64::from(std::process::id()).max(1));
    let header = store
        .import_jsonl_v4(&jsonl_v4, writer_id, LeaseEpoch::initial())
        .map_err(|error| format!("JSONL v4 import failed: {error}"))?;

    let out = SessionImportV4Output {
        session_id: header.session_id.as_u64(),
        active_branch_id: header.active_branch_id.as_u64(),
        revision: header.revision,
        lease_holder: header.lease_holder.as_u64(),
        lease_epoch: header.lease_epoch.as_u64(),
        context_key: execution_context_key(&header.context_scope),
        schema_version: header.schema_version.to_string(),
    };

    if json_out {
        print_json(&out)?;
    } else {
        println!("Imported OMS v2 JSONL v4 session:");
        println!("  session_id       : {}", out.session_id);
        println!("  active_branch_id : {}", out.active_branch_id);
        println!("  revision         : {}", out.revision);
        println!("  context_key      : {}", out.context_key);
        println!("  schema_version   : {}", out.schema_version);
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "public entry point taking one parameter per command line option"
)]
pub fn run_session_move(
    source_db: &Path,
    dest_db: &Path,
    coordinator_db: &Path,
    session_id: u64,
    tx_id: Option<u64>,
    source_node_id: u64,
    dest_node_id: u64,
    new_writer_id: Option<u64>,
    json_out: bool,
) -> OmsResult<()> {
    if session_id == 0 {
        return Err("--session-id must be >= 1".to_owned());
    }
    if source_node_id == 0 || dest_node_id == 0 {
        return Err("--source-node-id and --dest-node-id must be >= 1".to_owned());
    }
    if source_node_id == dest_node_id {
        return Err("--source-node-id and --dest-node-id must be distinct".to_owned());
    }

    let new_writer_raw = new_writer_id.unwrap_or_else(|| u64::from(std::process::id()).max(1));
    if new_writer_raw == 0 {
        return Err("--new-writer-id must be >= 1".to_owned());
    }

    let coordinator = TwoPhaseMoveCoordinator::open(coordinator_db).map_err(|error| {
        format!(
            "failed to open 2PC coordinator database `{}`: {error}",
            coordinator_db.display()
        )
    })?;
    let source = SqliteSessionStore::open(source_db).map_err(|error| {
        format!(
            "failed to open source session database `{}`: {error}",
            source_db.display()
        )
    })?;
    let dest = SqliteSessionStore::open(dest_db).map_err(|error| {
        format!(
            "failed to open destination session database `{}`: {error}",
            dest_db.display()
        )
    })?;

    let sid = SessionId::new(session_id);
    let src_node = NodeId::new(source_node_id);
    let dst_node = NodeId::new(dest_node_id);

    let move_tx_id = match tx_id {
        Some(0) => return Err("--tx-id must be >= 1".to_owned()),
        Some(explicit) => MoveTxId::new(explicit),
        None => coordinator
            .reserve_next_move_tx(sid, src_node, dst_node)
            .map_err(|error| format!("failed atomically reserving 2PC move tx_id: {error}"))?,
    };

    let report = execute_two_phase_session_move(
        &coordinator,
        &source,
        &dest,
        move_tx_id,
        sid,
        src_node,
        dst_node,
        EngineId::new(new_writer_raw),
    )
    .map_err(|error| format!("2PC session move failed: {error}"))?;

    let source_ms = source
        .move_state(report.session_id)
        .map_or_else(|_| "MovedOut".to_owned(), |ms| format!("{ms:?}"));
    let dest_ms = dest
        .move_state(report.session_id)
        .map_or_else(|_| "Active".to_owned(), |ms| format!("{ms:?}"));

    let out = SessionMoveOutput {
        tx_id: report.tx_id,
        session_id: report.session_id.as_u64(),
        source_node_id: report.source_node_id,
        dest_node_id: report.dest_node_id,
        committed_revision: report.committed_revision,
        snapshot_digest_hex: report.snapshot_digest_hex,
        source_final_epoch: report.source_final_epoch.as_u64(),
        staged_dest_prepare_epoch: report.staged_dest_prepare_epoch.as_u64(),
        dest_active_epoch: report.dest_active_epoch.as_u64(),
        dest_lease_holder: report.dest_lease_holder.as_u64(),
        coordinator_decision: format!("{:?}", report.coordinator_decision),
        source_move_state: source_ms,
        dest_move_state: dest_ms,
    };

    if json_out {
        print_json(&out)?;
    } else {
        println!("Completed Verus-verified 2PC session move:");
        println!("  tx_id               : {}", out.tx_id);
        println!("  session_id          : {}", out.session_id);
        println!(
            "  nodes               : {} -> {}",
            out.source_node_id, out.dest_node_id
        );
        println!("  committed_revision  : {}", out.committed_revision);
        println!("  snapshot_sha256     : {}", out.snapshot_digest_hex);
        println!("  source_move_state   : {}", out.source_move_state);
        println!("  dest_move_state     : {}", out.dest_move_state);
        println!("  dest_lease_holder   : {}", out.dest_lease_holder);
        println!("  dest_active_epoch   : {}", out.dest_active_epoch);
    }
    Ok(())
}

pub fn run_session_recover_move(
    source_db: &Path,
    dest_db: &Path,
    coordinator_db: &Path,
    tx_id: u64,
    fallback_writer_id: Option<u64>,
    json_out: bool,
) -> OmsResult<()> {
    if tx_id == 0 {
        return Err("--tx-id must be >= 1".to_owned());
    }
    let fallback_writer_raw =
        fallback_writer_id.unwrap_or_else(|| u64::from(std::process::id()).max(1));
    if fallback_writer_raw == 0 {
        return Err("--fallback-writer-id must be >= 1".to_owned());
    }

    let coordinator = TwoPhaseMoveCoordinator::open(coordinator_db).map_err(|error| {
        format!(
            "failed to open 2PC coordinator database `{}`: {error}",
            coordinator_db.display()
        )
    })?;
    let source = SqliteSessionStore::open(source_db).map_err(|error| {
        format!(
            "failed to open source session database `{}`: {error}",
            source_db.display()
        )
    })?;
    let dest = SqliteSessionStore::open(dest_db).map_err(|error| {
        format!(
            "failed to open destination session database `{}`: {error}",
            dest_db.display()
        )
    })?;

    let outcome = recover_two_phase_session_move(
        &coordinator,
        &source,
        &dest,
        MoveTxId::new(tx_id),
        EngineId::new(fallback_writer_raw),
    )
    .map_err(|error| format!("2PC session move recovery failed: {error}"))?;

    let out = match outcome {
        MoveRecoveryOutcome::RolledForwardCommit(rep) => {
            let source_ms = source
                .move_state(rep.session_id)
                .map_or_else(|_| "MovedOut".to_owned(), |ms| format!("{ms:?}"));
            let dest_ms = dest
                .move_state(rep.session_id)
                .ok()
                .map(|ms| format!("{ms:?}"));
            SessionRecoverMoveOutput {
                tx_id: rep.tx_id,
                outcome: "rolled_forward_commit",
                session_id: rep.session_id.as_u64(),
                revision: rep.committed_revision,
                active_lease_holder: rep.dest_lease_holder.as_u64(),
                active_lease_epoch: rep.dest_active_epoch.as_u64(),
                snapshot_digest_hex: Some(rep.snapshot_digest_hex),
                source_move_state: source_ms,
                dest_move_state: dest_ms,
            }
        }
        MoveRecoveryOutcome::AbortedBackToSource {
            tx_id,
            session_id,
            restored_source_header,
            dest_move_state,
        } => {
            let source_ms = source
                .move_state(session_id)
                .map_or_else(|_| "Active".to_owned(), |ms| format!("{ms:?}"));
            SessionRecoverMoveOutput {
                tx_id,
                outcome: "aborted_back_to_source",
                session_id: session_id.as_u64(),
                revision: restored_source_header.revision,
                active_lease_holder: restored_source_header.lease_holder.as_u64(),
                active_lease_epoch: restored_source_header.lease_epoch.as_u64(),
                snapshot_digest_hex: None,
                source_move_state: source_ms,
                dest_move_state: dest_move_state.map(|ms| format!("{ms:?}")),
            }
        }
    };

    if json_out {
        print_json(&out)?;
    } else {
        println!("Recovered 2PC session move:");
        println!("  tx_id               : {}", out.tx_id);
        println!("  outcome             : {}", out.outcome);
        println!("  session_id          : {}", out.session_id);
        println!("  revision            : {}", out.revision);
        println!("  source_move_state   : {}", out.source_move_state);
        if let Some(ref dms) = out.dest_move_state {
            println!("  dest_move_state     : {dms}");
        }
        println!("  active_lease_holder : {}", out.active_lease_holder);
        println!("  active_lease_epoch  : {}", out.active_lease_epoch);
    }
    Ok(())
}

// ============================================================================
// Coordination Daemon Operations (`oms-next daemon ...`)
// ============================================================================

#[derive(Debug, Serialize)]
struct DaemonServeReadyOutput {
    status: &'static str,
    socket: PathBuf,
    daemon_pid: u32,
}

#[derive(Debug, Serialize)]
struct DaemonPingOutput {
    status: &'static str,
    socket: PathBuf,
    daemon_pid: u32,
}

pub async fn run_daemon_serve(socket: &Path, json_out: bool) -> OmsResult<()> {
    let server = DaemonServer::bind(socket, DaemonServices::new()).map_err(|error| {
        format!(
            "failed to bind daemon socket `{}`: {error}",
            socket.display()
        )
    })?;
    let handle = server.spawn();

    let ready = DaemonServeReadyOutput {
        status: "listening",
        socket: handle.socket_path().to_path_buf(),
        daemon_pid: std::process::id(),
    };
    if json_out {
        print_json(&ready)?;
    } else {
        println!(
            "OMS coordination daemon listening on {} (pid={}, mode=0600)",
            ready.socket.display(),
            ready.daemon_pid
        );
    }
    #[expect(
        clippy::let_underscore_must_use,
        reason = "best-effort flush of the ready notice; the daemon serves regardless"
    )]
    let _ = std::io::stdout().flush();

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|error| format!("failed to install SIGTERM handler: {error}"))?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .map_err(|error| format!("failed to install SIGINT handler: {error}"))?;

    tokio::select! {
        _ = sigterm.recv() => {}
        _ = sigint.recv() => {}
    }

    handle.shutdown().await;
    Ok(())
}

pub async fn run_daemon_ping(socket: &Path, json_out: bool) -> OmsResult<()> {
    let mut client = DaemonClient::connect(socket).await.map_err(|error| {
        format!(
            "failed to connect to daemon socket `{}`: {error}",
            socket.display()
        )
    })?;
    let daemon_pid = client
        .ping()
        .await
        .map_err(|error| format!("daemon ping failed: {error}"))?;

    let out = DaemonPingOutput {
        status: "pong",
        socket: socket.to_path_buf(),
        daemon_pid,
    };

    if json_out {
        print_json(&out)?;
    } else {
        println!(
            "pong (daemon_pid={}, socket={})",
            out.daemon_pid,
            out.socket.display()
        );
    }
    Ok(())
}

// ============================================================================
// Deterministic Static Profile Builder (`oms-next build`)
// ============================================================================

#[derive(Debug, Serialize)]
struct BuildProfileOutput {
    profile_name: String,
    binary_name: String,
    output_dir: PathBuf,
    cargo_toml_path: PathBuf,
    main_rs_path: PathBuf,
    attestation_path: PathBuf,
    attestation_sha256: String,
    verus_kernel_tree_sha256: String,
    signed: bool,
    signer_public_key_hex: Option<String>,
    signature_hex: Option<String>,
    static_tcb_crates_count: usize,
    bundled_confined_artifacts_count: usize,
    bundled_artifact_paths: Vec<PathBuf>,
    compiled_binary_path: Option<PathBuf>,
}

fn load_ed25519_signing_key_file(path: &Path) -> OmsResult<SigningKey> {
    let meta = fs::symlink_metadata(path).map_err(|error| {
        format!(
            "failed to stat --signing-key-file `{}`: {error}",
            path.display()
        )
    })?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "--signing-key-file `{}` must not be a symlink",
            path.display()
        ));
    }
    if !meta.is_file() {
        return Err(format!(
            "--signing-key-file `{}` must be a regular file",
            path.display()
        ));
    }
    let raw = fs::read_to_string(path).map_err(|error| {
        format!(
            "failed to read --signing-key-file `{}`: {error}",
            path.display()
        )
    })?;
    let decoded = hex::decode(raw.trim()).map_err(|error| {
        format!(
            "invalid hex in --signing-key-file `{}` (expected 64-char hex Ed25519 secret key): {error}",
            path.display()
        )
    })?;
    let secret_bytes: [u8; 32] = decoded.try_into().map_err(|_| {
        format!(
            "invalid Ed25519 secret key length in `{}` (expected 32 bytes / 64 hex chars)",
            path.display()
        )
    })?;
    Ok(SigningKey::from_bytes(&secret_bytes))
}

#[expect(
    clippy::too_many_arguments,
    reason = "public entry point taking one parameter per command line option"
)]
pub fn run_build_profile(
    profile_path: &Path,
    output_dir: &Path,
    tcb_opt_in: Option<&Path>,
    compile: bool,
    release: bool,
    cargo_target_dir: Option<PathBuf>,
    signing_key_file: Option<&Path>,
    json_out: bool,
) -> OmsResult<()> {
    let profile_spec = ProfileSpec::from_toml_file(profile_path).map_err(|error| {
        format!(
            "invalid profile specification `{}`: {error}",
            profile_path.display()
        )
    })?;

    let opt_in_manifest = match tcb_opt_in {
        Some(opt_in_path) => TcbOptInManifest::from_toml_file(opt_in_path).map_err(|error| {
            format!(
                "invalid TCB opt-in manifest `{}`: {error}",
                opt_in_path.display()
            )
        })?,
        None => TcbOptInManifest {
            opt_in_schema_version: TCB_OPT_IN_SCHEMA_VERSION.to_owned(),
            profile_name: profile_spec.profile_name.clone(),
            approved_by: String::new(),
            approved_modules: Vec::new(),
        },
    };

    let signing_key = match signing_key_file {
        Some(sk_path) => Some(load_ed25519_signing_key_file(sk_path)?),
        None => None,
    };

    let options = AssembleOptions {
        signing_key,
        compile_binary: compile,
        release_mode: release,
        cargo_target_dir,
        cargo_bin: None,
        rustc_bin: None,
    };

    let report = assemble_profile_bundle(&profile_spec, &opt_in_manifest, output_dir, &options)
        .map_err(|error| format!("profile assembly failed: {error}"))?;

    let (signed, signer_public_key_hex, signature_hex) = match report.attestation.signature {
        Some(ref sig) => (
            true,
            Some(sig.public_key_hex.clone()),
            Some(sig.signature_hex.clone()),
        ),
        None => (false, None, None),
    };

    let out = BuildProfileOutput {
        profile_name: report.attestation.profile_name,
        binary_name: report.attestation.binary_name,
        output_dir: report.output_dir,
        cargo_toml_path: report.cargo_toml_path,
        main_rs_path: report.main_rs_path,
        attestation_path: report.attestation_path,
        attestation_sha256: report.attestation.attestation_sha256,
        verus_kernel_tree_sha256: report.attestation.verus_kernel_tree_sha256,
        signed,
        signer_public_key_hex,
        signature_hex,
        static_tcb_crates_count: report.attestation.static_tcb_crates.len(),
        bundled_confined_artifacts_count: report.attestation.bundled_confined_artifacts.len(),
        bundled_artifact_paths: report.bundled_artifact_paths,
        compiled_binary_path: report.compiled_binary_path,
    };

    if json_out {
        print_json(&out)?;
    } else {
        println!("Assembled OMS static profile bundle:");
        println!("  profile_name       : {}", out.profile_name);
        println!("  binary_name        : {}", out.binary_name);
        println!("  output_dir         : {}", out.output_dir.display());
        println!("  cargo_toml         : {}", out.cargo_toml_path.display());
        println!("  main_rs            : {}", out.main_rs_path.display());
        println!("  attestation        : {}", out.attestation_path.display());
        println!("  attestation_sha256 : {}", out.attestation_sha256);
        println!("  verus_kernel_sha   : {}", out.verus_kernel_tree_sha256);
        println!("  ed25519_signed     : {}", out.signed);
        println!("  static_tcb_crates  : {}", out.static_tcb_crates_count);
        println!(
            "  bundled_confined   : {}",
            out.bundled_confined_artifacts_count
        );
        if let Some(ref bin) = out.compiled_binary_path {
            println!("  compiled_binary    : {}", bin.display());
        }
    }
    Ok(())
}
