//! `oms-next` CLI entrypoint — lean-by-default, formally verified, pick-your-own-modules
//! OMS v2 Rust coding agent.

#![forbid(unsafe_code)]
#![expect(clippy::print_stderr, reason = "command line output")]

use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use clap::{Args, Parser, Subcommand};
use oms_contracts::ExecutionContextScope;
use oms_next::{
    config::{
        ExecutionModeChoice, MemoryBackendChoice, ObserverChoice, OmsNextConfig, OmsResult,
        ToolPackPreset, default_data_dir, resolve_workspace_policy,
    },
    doctor::{
        BeadsAction, apply_module_selection, run_beads_cmd, run_bedrock_models_cmd, run_doctor,
        run_init_wizard_with_path, run_memory_cmd, run_module_disable_with_path,
        run_module_enable_with_path, run_module_list, run_providers_cmd, run_tools_cmd,
    },
    ops::{
        run_build_profile, run_daemon_ping, run_daemon_serve, run_profile_show,
        run_session_export_v4, run_session_import_v3, run_session_import_v4, run_session_list,
        run_session_move, run_session_recover_move, run_single_turn, run_store_grant,
        run_store_init_dev, run_store_install, run_store_publish_dev, run_store_verify,
    },
    runtime_stack::RuntimeLaunchOptions,
    termination::interrupted,
};

/// Longest wait for tasks and blocked calls after a command ended. Dropped tool tasks kill their
/// child processes in this time.
const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Parser)]
#[command(
    name = "oms-next",
    version,
    about = "OMS v2 (oms-next) — lean-by-default, formally verified, pick-your-own-modules Rust coding agent"
)]
struct Cli {
    /// Emit machine-readable JSON output on stdout.
    #[arg(long, global = true)]
    json: bool,

    /// Path to a custom secret-free `config.toml` (defaults to `~/.config/oms-next/config.toml`).
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Launch the interactive 1:1 `oh-my-soup` graphical TUI (also the default when running bare `oms-next`).
    Tui(TuiArgs),
    /// Interactive or scripted zero-bloat setup wizard (`~/.config/oms-next/config.toml`).
    Init(InitArgs),
    /// Manage opt-in compile-time modules and rebuild your lean `oms-next` binary.
    Module {
        #[command(subcommand)]
        command: ModuleCommands,
    },
    /// Inspect Verus kernels, OS confinement, compiled modules, providers, tools & config paths.
    Doctor(DoctorArgs),
    /// Execute a single durable turn against the selected provider & tools.
    Run(RunArgs),
    /// List all 9 opt-in LLM providers and their compile/credential status.
    Providers,
    /// Amazon Bedrock control-plane utilities (live model & inference profile discovery; requires `provider-bedrock`).
    Bedrock {
        #[command(subcommand)]
        command: BedrockCommands,
    },
    /// List all 10 opt-in tool packs (compiled vs dynamically store-installable).
    Tools,
    /// Inspect active memory backend status or run a recall query.
    Memory {
        #[command(subcommand)]
        command: MemoryCommands,
    },
    /// Manage workspace tasks on the Verus-verified Beads dependency DAG (requires `tool-board`).
    Beads(BeadsArgs),
    /// Run the Agent Client Protocol (ACP) JSON-RPC 2.0 IDE server over stdio (requires `frontend-acp`).
    Acp(AcpArgs),
    /// Manage local/TUF signed module stores, context-bound host grants & installed profiles.
    Store {
        #[command(subcommand)]
        command: StoreCommands,
    },
    /// Inspect, import/export (v3/v4 JSONL), and move durable SQLite WAL sessions via Verus 2PC.
    Session {
        #[command(subcommand)]
        command: SessionCommands,
    },
    /// Run or ping the per-user OMS coordination daemon over a `0o600` Unix domain socket.
    Daemon {
        #[command(subcommand)]
        command: DaemonCommands,
    },
    /// Assemble (and optionally compile) a deterministic custom static profile binary with TCB attestation.
    Build(BuildArgs),
}

#[derive(Debug, Clone, Args, Default)]
#[cfg_attr(
    not(feature = "frontend-tui"),
    allow(
        dead_code,
        reason = "the options are read only when the terminal UI is compiled in"
    )
)]
struct TuiArgs {
    /// Workspace root directory (defaults to current working directory).
    #[arg(long)]
    workspace: Option<PathBuf>,
    /// Local OMS host data directory (defaults to `~/.local/share/oms-next`).
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// Numeric non-zero session ID (resumes if it already exists).
    #[arg(long)]
    session_id: Option<u64>,
    /// Provider override (`openai`, `anthropic`, `google`, `bedrock`, `ollama`, `azure`, `vertex`, `openrouter`, `xai`).
    #[arg(long)]
    provider: Option<String>,
    /// Model selector override (`provider/model[:effort]` or bare model ID).
    #[arg(long)]
    model: Option<String>,
    /// Thinking/reasoning effort override (`off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`).
    #[arg(long)]
    effort: Option<String>,
    /// Custom provider endpoint URL override.
    #[arg(long)]
    endpoint: Option<String>,
    /// Built-in tool pack preset (`standard`, `safe`, `full`, `none`, or comma-separated tool names).
    #[arg(long)]
    tools: Option<String>,
    /// Memory backend override (`mnemopi`, `local`, `off`).
    #[arg(long)]
    memory: Option<String>,
    /// Trajectory observer override (`observational`, `off`).
    #[arg(long)]
    observer: Option<String>,
    /// Execution mode override (`normal`, `plan`, `explore`).
    #[arg(long)]
    mode: Option<String>,
    /// Installed verified confined store module ID(s) to load (repeatable).
    #[arg(long = "module")]
    modules: Vec<String>,
    /// Built-in TUI theme (`dark`, `light`, `alabaster`, `amethyst`).
    #[arg(long)]
    theme: Option<String>,
    /// Built-in composer frame shape (`band`, `box`, `claude`, `pi`, `borderless`, `rule`, `field`, `rail`).
    #[arg(long)]
    shape: Option<String>,
    /// Auto-approve tool capability requests instead of using the R16 approval dock.
    #[arg(long)]
    auto_approve: bool,
    /// Full autonomous approval bypass (`--yolo`).
    #[arg(long)]
    yolo: bool,
    /// Run graphical TUI offline without requiring live provider credentials.
    #[arg(long)]
    offline: bool,
    /// Optional `~/.oms/agent` legacy catalog directory override.
    #[arg(long)]
    oms_agent_dir: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct InitArgs {
    /// Non-interactive mode using CLI flags or lean defaults.
    #[arg(long, short = 'y', visible_alias = "non-interactive")]
    yes: bool,
    /// Immediately rebuild & install `~/.local/bin/oms-next` with the selected modules.
    #[arg(long)]
    apply: bool,
    /// Build optimized release binary when `--apply` is set.
    #[arg(long)]
    release: bool,
    /// Comma-separated modules or Cargo features to enable (e.g. `tui,anthropic,files,mnemopi`).
    #[arg(long)]
    modules: Option<String>,
    /// Default provider ID to save in config.toml.
    #[arg(long)]
    provider: Option<String>,
    /// Default model selector to save in config.toml.
    #[arg(long)]
    model: Option<String>,
    /// Default TUI theme (`dark`, `light`, `alabaster`, `amethyst`).
    #[arg(long)]
    theme: Option<String>,
    /// Default composer shape (`band`, `box`, `claude`, `pi`, `borderless`, `rule`, `field`, `rail`).
    #[arg(long)]
    shape: Option<String>,
}

#[derive(Debug, Subcommand)]
enum ModuleCommands {
    /// List all 24 opt-in modules with compile-time and profile status.
    List,
    /// Enable one or more opt-in modules in your profile.
    Enable {
        /// Module aliases, Cargo feature flags, or repo names.
        #[arg(required = true)]
        mods: Vec<String>,
        /// Immediately rebuild & install `~/.local/bin/oms-next`.
        #[arg(long)]
        apply: bool,
        /// Build optimized release binary when `--apply` is set.
        #[arg(long)]
        release: bool,
    },
    /// Disable one or more opt-in modules in your profile.
    Disable {
        /// Module aliases, Cargo feature flags, or repo names.
        #[arg(required = true)]
        mods: Vec<String>,
        /// Immediately rebuild & install `~/.local/bin/oms-next`.
        #[arg(long)]
        apply: bool,
        /// Build optimized release binary when `--apply` is set.
        #[arg(long)]
        release: bool,
    },
    /// Rebuild & install `~/.local/bin/oms-next` with ONLY the modules enabled in config.toml.
    Apply {
        /// Build optimized release binary (defaults to fast local debug build).
        #[arg(long)]
        release: bool,
    },
}

#[derive(Debug, Args)]
struct DoctorArgs {
    /// Workspace directory to inspect (defaults to current working directory).
    #[arg(long)]
    workspace: Option<PathBuf>,
    /// Local OMS host data directory (defaults to `~/.local/share/oms-next`).
    #[arg(long)]
    data_dir: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct RunArgs {
    /// User prompt text to execute.
    prompt: String,
    /// Workspace root directory (defaults to current working directory).
    #[arg(long)]
    workspace: Option<PathBuf>,
    /// Local OMS host data directory (defaults to `~/.local/share/oms-next`).
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// Numeric non-zero session ID (resumes if it already exists).
    #[arg(long)]
    session_id: Option<u64>,
    /// Provider override.
    #[arg(long)]
    provider: Option<String>,
    /// Model selector override.
    #[arg(long)]
    model: Option<String>,
    /// Thinking/reasoning effort override (`off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`).
    #[arg(long)]
    effort: Option<String>,
    /// Custom provider endpoint URL override.
    #[arg(long)]
    endpoint: Option<String>,
    /// Tool pack preset (`standard`, `safe`, `full`, `none`, or comma-separated tool names).
    #[arg(long)]
    tools: Option<String>,
    /// Memory backend override (`mnemopi`, `local`, `off`).
    #[arg(long)]
    memory: Option<String>,
    /// Trajectory observer override (`observational`, `off`).
    #[arg(long)]
    observer: Option<String>,
    /// Execution mode override (`normal`, `plan`, `explore`).
    #[arg(long)]
    mode: Option<String>,
    /// Installed verified confined store module ID(s) to load (repeatable).
    #[arg(long = "module")]
    modules: Vec<String>,
    /// Auto-approve tool capability requests.
    #[arg(long)]
    auto_approve: bool,
    /// Full autonomous approval bypass (`--yolo`).
    #[arg(long)]
    yolo: bool,
    /// Optional `~/.oms/agent` legacy catalog directory override.
    #[arg(long)]
    oms_agent_dir: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum BedrockCommands {
    /// Discover live Bedrock inference profiles and foundation models in an AWS region.
    Models {
        /// AWS region override (defaults to `AWS_REGION` / `AWS_DEFAULT_REGION` / profile region / `us-east-1`).
        #[arg(long)]
        region: Option<String>,
        /// AWS shared profile name from `~/.aws/{credentials,config}`.
        #[arg(long)]
        profile: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum MemoryCommands {
    /// Show memory backend status & entry count.
    Status {
        /// Workspace directory used to resolve project memory scope (defaults to current working directory).
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Local OMS host data directory.
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Memory backend override (`mnemopi`, `local`, `off`).
        #[arg(long)]
        backend: Option<String>,
        /// Explicit memory scope override (`user` or `project`).
        #[arg(long)]
        scope: Option<String>,
    },
    /// Query persistent memory for matching notes / beliefs.
    Recall {
        /// Search query string.
        query: String,
        /// Maximum entries to return.
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Workspace directory used to resolve project memory scope (defaults to current working directory).
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Local OMS host data directory.
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Memory backend override (`mnemopi`, `local`, `off`).
        #[arg(long)]
        backend: Option<String>,
        /// Explicit memory scope override (`user` or `project`).
        #[arg(long)]
        scope: Option<String>,
    },
}

#[derive(Debug, Args)]
struct BeadsArgs {
    /// Workspace directory containing `.beads/oms-beads.sqlite` (defaults to current working directory).
    #[arg(long, global = true)]
    workspace: Option<PathBuf>,

    #[command(subcommand)]
    command: BeadsSubcommands,
}

#[derive(Debug, Subcommand)]
enum BeadsSubcommands {
    /// List all Beads issues in the workspace.
    List,
    /// List unblocked ready-frontier issues computed by Verus-verified `oms-beads-kernel`.
    Ready,
    /// Create a new Beads issue.
    Add {
        /// Issue title.
        title: String,
        /// Priority 0 (highest) through 4 (lowest).
        #[arg(long, default_value_t = 2)]
        priority: u8,
        /// Actor creating the issue (defaults to `$USER` or `"cli"`).
        #[arg(long)]
        actor: Option<String>,
    },
    /// Atomically claim an issue (`status -> in_progress`).
    Claim {
        /// Issue ID (e.g. `bd-1`).
        id: String,
        /// Actor claiming the issue (defaults to `$USER` or `"cli"`).
        #[arg(long)]
        actor: Option<String>,
    },
    /// Close an issue with an optional completion reason.
    Close {
        /// Issue ID (e.g. `bd-1`).
        id: String,
        /// Optional completion reason.
        #[arg(long, default_value = "")]
        reason: String,
    },
    /// Add a blocking DAG edge (`child` depends on `blocker`), rejecting cycles fail-closed.
    Dep {
        /// Dependent child issue ID.
        child: String,
        /// Blocking prerequisite issue ID.
        blocker: String,
    },
}

#[derive(Debug, Args)]
#[cfg_attr(
    not(feature = "frontend-acp"),
    allow(
        dead_code,
        reason = "the options are read only when the ACP server is compiled in"
    )
)]
struct AcpArgs {
    /// Workspace root directory (defaults to current working directory).
    #[arg(long)]
    workspace: Option<PathBuf>,
    /// Local OMS host data directory (defaults to `~/.local/share/oms-next`).
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// Provider override.
    #[arg(long)]
    provider: Option<String>,
    /// Model selector override.
    #[arg(long)]
    model: Option<String>,
    /// Tool pack preset (`standard`, `safe`, `full`, `none`, or comma-separated tool names).
    #[arg(long)]
    tools: Option<String>,
    /// Memory backend override (`mnemopi`, `local`, `off`).
    #[arg(long)]
    memory: Option<String>,
    /// Auto-approve tool capability requests.
    #[arg(long)]
    auto_approve: bool,
    /// Optional `~/.oms/agent` legacy catalog directory override.
    #[arg(long)]
    oms_agent_dir: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum StoreCommands {
    /// Initialize a local dev store with a fresh Ed25519 keypair and signed empty index.
    InitDev {
        #[arg(long)]
        store_dir: PathBuf,
        #[arg(long)]
        key_out: PathBuf,
        #[arg(long)]
        pubkey_out: PathBuf,
        #[arg(long)]
        trust_root: String,
    },
    /// Package a compiled module binary + manifest into a local dev store and re-sign the index.
    PublishDev {
        #[arg(long)]
        store_dir: PathBuf,
        #[arg(long)]
        key_file: PathBuf,
        #[arg(long)]
        trust_root: String,
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        binary: PathBuf,
    },
    /// Authenticate a store target and record an explicit context-bound capability grant locally.
    Grant {
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        store_root: Option<String>,
        #[arg(long)]
        pubkey: Option<String>,
        #[arg(long)]
        repo_url: Option<String>,
        #[arg(long)]
        bootstrap_root: Option<PathBuf>,
        #[arg(long)]
        offline: bool,
        #[arg(long)]
        trust_root: String,
        #[arg(long)]
        module: String,
        #[arg(long)]
        version: Option<String>,
        #[arg(long, default_value = "user")]
        context: String,
    },
    /// Verify, extract, confined-handshake, and install a module from a local signed store.
    Install {
        module_id: String,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        store_root: String,
        #[arg(long)]
        pubkey: String,
        #[arg(long)]
        trust_root: String,
        #[arg(long)]
        version: Option<String>,
        #[arg(long, default_value = "user")]
        context: String,
        #[arg(long)]
        allow_ungranted: bool,
    },
    /// Re-hash every file in an installed module generation and verify grant + lockfile integrity.
    Verify {
        module_id: String,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long, default_value = "user")]
        context: String,
    },
    /// Show active installed store modules, digests, trust roots, and host grants for a context.
    Profile {
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long, default_value = "user")]
        context: String,
    },
}

#[derive(Debug, Subcommand)]
enum SessionCommands {
    /// List sessions stored in `sessions.sqlite`.
    List {
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Maximum number of sessions to return.
        #[arg(long, default_value_t = 100)]
        limit: usize,
        /// Pagination offset into sessions ordered by session_id ASC.
        #[expect(clippy::doc_markdown, reason = "clap prints this comment as help text")]
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    /// Atomically import a legacy `oh-my-soup` JSONL v3 session into SQLite WAL.
    ImportV3 {
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        jsonl: PathBuf,
        #[arg(long)]
        session_id: u64,
    },
    /// Export an OMS v2 session from SQLite WAL into lossless versioned JSONL v4 format.
    ExportV4 {
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        session_id: u64,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Atomically validate and import an OMS v2 JSONL v4 session into SQLite WAL.
    ImportV4 {
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        jsonl: PathBuf,
    },
    /// Atomically move a durable session across databases via Verus-verified 2PC.
    Move {
        #[arg(long)]
        source_db: PathBuf,
        #[arg(long)]
        dest_db: PathBuf,
        #[arg(long)]
        coordinator_db: PathBuf,
        #[arg(long)]
        session_id: u64,
        #[arg(long)]
        tx_id: Option<u64>,
        #[arg(long, default_value_t = 1)]
        source_node_id: u64,
        #[arg(long, default_value_t = 2)]
        dest_node_id: u64,
        #[arg(long)]
        new_writer_id: Option<u64>,
    },
    /// Reconcile an interrupted 2PC session move (`Commit` roll-forward or conservative `Abort`).
    RecoverMove {
        #[arg(long)]
        source_db: PathBuf,
        #[arg(long)]
        dest_db: PathBuf,
        #[arg(long)]
        coordinator_db: PathBuf,
        #[arg(long)]
        tx_id: u64,
        #[arg(long)]
        fallback_writer_id: Option<u64>,
    },
}

#[derive(Debug, Subcommand)]
enum DaemonCommands {
    /// Bind and serve the per-user OMS coordination daemon over a `0o600` Unix domain socket.
    Serve {
        #[arg(long)]
        socket: PathBuf,
    },
    /// Ping a running OMS coordination daemon over its Unix domain socket.
    Ping {
        #[arg(long)]
        socket: PathBuf,
    },
}

#[derive(Debug, Args)]
struct BuildArgs {
    /// Path to declarative static profile specification (`oms-profile.toml`).
    #[arg(long)]
    profile: PathBuf,
    /// Destination directory for generated Cargo crate and `TCB_BUILD_ATTESTATION.json`.
    #[arg(long, visible_alias = "output-dir")]
    output: PathBuf,
    /// Optional explicit operator TCB approval manifest (`tcb-opt-in.toml`).
    #[arg(long)]
    tcb_opt_in: Option<PathBuf>,
    /// Invoke `cargo build` on the generated profile crate.
    #[arg(long)]
    compile: bool,
    /// Compile with `--release` when `--compile` is enabled.
    #[arg(long)]
    release: bool,
    /// Optional explicit `CARGO_TARGET_DIR` when `--compile` is enabled.
    #[arg(long)]
    cargo_target_dir: Option<PathBuf>,
    /// Optional path to a 32-byte hex Ed25519 secret signing key file to sign the attestation.
    #[arg(long)]
    signing_key_file: Option<PathBuf>,
}

fn default_workspace() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn default_actor(explicit: Option<String>) -> String {
    if let Some(actor) = explicit.filter(|name| !name.trim().is_empty()) {
        return actor;
    }
    std::env::var("USER")
        .ok()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "cli".to_owned())
}

fn parse_optional_memory(raw: Option<&str>) -> OmsResult<Option<MemoryBackendChoice>> {
    match raw {
        Some(value) => MemoryBackendChoice::parse(value).map(Some).ok_or_else(|| {
            format!("invalid --memory `{value}` (expected `mnemopi`, `local`, or `off`)")
        }),
        None => Ok(None),
    }
}

fn parse_optional_observer(raw: Option<&str>) -> OmsResult<Option<ObserverChoice>> {
    match raw {
        Some(value) => ObserverChoice::parse(value).map(Some).ok_or_else(|| {
            format!("invalid --observer `{value}` (expected `observational` or `off`)")
        }),
        None => Ok(None),
    }
}

fn parse_optional_mode(raw: Option<&str>) -> OmsResult<Option<ExecutionModeChoice>> {
    match raw {
        Some(value) => ExecutionModeChoice::parse(value).map(Some).ok_or_else(|| {
            format!("invalid --mode `{value}` (expected `normal`, `plan`, or `explore`)")
        }),
        None => Ok(None),
    }
}

fn parse_optional_effort(raw: Option<&str>) -> OmsResult<Option<String>> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => {
            let norm = value.to_ascii_lowercase();
            if matches!(
                norm.as_str(),
                "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
            ) {
                Ok(Some(norm))
            } else {
                Err(format!(
                    "invalid --effort `{value}` (expected `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, or `max`)"
                ))
            }
        }
        None => Ok(None),
    }
}

fn resolve_memory_scope(
    workspace: Option<PathBuf>,
    data_dir: &Path,
    explicit_data_dir: bool,
    scope_override: Option<&str>,
) -> OmsResult<ExecutionContextScope> {
    let ws = workspace.unwrap_or_else(default_workspace);
    match scope_override
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(raw)
            if raw.eq_ignore_ascii_case("user") || raw.eq_ignore_ascii_case("user_global") =>
        {
            Ok(ExecutionContextScope::UserGlobal)
        }
        Some(raw) if raw.eq_ignore_ascii_case("project") => {
            let canonical_ws = std::fs::canonicalize(&ws).unwrap_or(ws);
            Ok(oms_store::project_context_scope(&canonical_ws))
        }
        Some(raw) => Err(format!(
            "invalid --scope `{raw}` (expected `user` or `project`)"
        )),
        None => {
            let (scope, _expose) = resolve_workspace_policy(&ws, data_dir, explicit_data_dir)?;
            Ok(scope)
        }
    }
}

#[cfg(feature = "frontend-tui")]
fn build_launch_options_from_tui(args: &TuiArgs) -> OmsResult<RuntimeLaunchOptions> {
    if matches!(args.session_id, Some(0)) {
        return Err("--session-id must be >= 1".to_owned());
    }
    let explicit_data_dir = args.data_dir.is_some();
    Ok(RuntimeLaunchOptions {
        workspace: args.workspace.clone().unwrap_or_else(default_workspace),
        data_dir: args.data_dir.clone().unwrap_or_else(default_data_dir),
        explicit_data_dir,
        session_id: args.session_id,
        branch_id: None,
        require_existing_session: false,
        provider_override: args.provider.clone(),
        model_override: args.model.clone(),
        endpoint_override: args.endpoint.clone(),
        thinking_effort_override: parse_optional_effort(args.effort.as_deref())?,
        tools_override: args.tools.as_deref().map(ToolPackPreset::parse),
        memory_override: parse_optional_memory(args.memory.as_deref())?,
        observer_override: parse_optional_observer(args.observer.as_deref())?,
        mode_override: parse_optional_mode(args.mode.as_deref())?,
        goal_override: None,
        explicit_store_modules: args.modules.clone(),
        auto_approve: args.auto_approve,
        yolo: args.yolo,
        oms_agent_dir: args.oms_agent_dir.clone(),
    })
}

fn build_launch_options_from_run(args: &RunArgs) -> OmsResult<RuntimeLaunchOptions> {
    if matches!(args.session_id, Some(0)) {
        return Err("--session-id must be >= 1".to_owned());
    }
    let explicit_data_dir = args.data_dir.is_some();
    Ok(RuntimeLaunchOptions {
        workspace: args.workspace.clone().unwrap_or_else(default_workspace),
        data_dir: args.data_dir.clone().unwrap_or_else(default_data_dir),
        explicit_data_dir,
        session_id: args.session_id,
        branch_id: None,
        require_existing_session: false,
        provider_override: args.provider.clone(),
        model_override: args.model.clone(),
        endpoint_override: args.endpoint.clone(),
        thinking_effort_override: parse_optional_effort(args.effort.as_deref())?,
        tools_override: args.tools.as_deref().map(ToolPackPreset::parse),
        memory_override: parse_optional_memory(args.memory.as_deref())?,
        observer_override: parse_optional_observer(args.observer.as_deref())?,
        mode_override: parse_optional_mode(args.mode.as_deref())?,
        goal_override: None,
        explicit_store_modules: args.modules.clone(),
        auto_approve: args.auto_approve,
        yolo: args.yolo,
        oms_agent_dir: args.oms_agent_dir.clone(),
    })
}

#[cfg(feature = "frontend-acp")]
fn build_launch_options_from_acp(args: &AcpArgs) -> OmsResult<RuntimeLaunchOptions> {
    let explicit_data_dir = args.data_dir.is_some();
    Ok(RuntimeLaunchOptions {
        workspace: args.workspace.clone().unwrap_or_else(default_workspace),
        data_dir: args.data_dir.clone().unwrap_or_else(default_data_dir),
        explicit_data_dir,
        session_id: None,
        branch_id: None,
        require_existing_session: false,
        provider_override: args.provider.clone(),
        model_override: args.model.clone(),
        endpoint_override: None,
        thinking_effort_override: None,
        tools_override: args.tools.as_deref().map(ToolPackPreset::parse),
        memory_override: parse_optional_memory(args.memory.as_deref())?,
        observer_override: None,
        mode_override: None,
        goal_override: None,
        explicit_store_modules: Vec::new(),
        auto_approve: args.auto_approve,
        yolo: false,
        oms_agent_dir: args.oms_agent_dir.clone(),
    })
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("error: failed to build Tokio runtime: {err}");
            return ExitCode::FAILURE;
        }
    };

    let json_out = cli.json;
    let result = rt.block_on(dispatch(cli));
    // Dropping the runtime instead would wait without limit for a blocked call, such as a DNS
    // lookup or a read from stdin.
    rt.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);

    let Err(msg) = result else {
        return ExitCode::SUCCESS;
    };
    let report = if json_out {
        serde_json::json!({ "error": msg }).to_string()
    } else {
        format!("error: {msg}")
    };
    #[expect(
        clippy::let_underscore_must_use,
        reason = "the terminal may be closed, and the exit code still reports the failure"
    )]
    let _ = writeln!(io::stderr(), "{report}");
    ExitCode::FAILURE
}

async fn dispatch(cli: Cli) -> OmsResult<()> {
    let json_out = cli.json;
    let config_override = cli.config.clone();
    let mut cfg = match &config_override {
        Some(path) => OmsNextConfig::load_from_path(path)?,
        None => OmsNextConfig::load_default()?,
    };

    match cli.command {
        None => dispatch_bare_default(cfg, config_override, json_out).await,
        Some(Commands::Tui(args)) => dispatch_tui(cfg, config_override, args).await,
        Some(Commands::Init(args)) => run_init_wizard_with_path(
            &mut cfg,
            config_override.as_deref(),
            args.yes,
            args.apply,
            args.release,
            args.modules.as_deref(),
            args.provider.as_deref(),
            args.model.as_deref(),
            args.theme.as_deref(),
            args.shape.as_deref(),
        ),
        Some(Commands::Module { command }) => match command {
            ModuleCommands::List => run_module_list(&cfg, json_out),
            ModuleCommands::Enable {
                mods,
                apply,
                release,
            } => run_module_enable_with_path(
                &mut cfg,
                config_override.as_deref(),
                &mods,
                apply,
                release,
                json_out,
            ),
            ModuleCommands::Disable {
                mods,
                apply,
                release,
            } => run_module_disable_with_path(
                &mut cfg,
                config_override.as_deref(),
                &mods,
                apply,
                release,
                json_out,
            ),
            ModuleCommands::Apply { release } => apply_module_selection(&cfg, release),
        },
        Some(Commands::Doctor(args)) => {
            let workspace = args.workspace.unwrap_or_else(default_workspace);
            let data_dir = args.data_dir.unwrap_or_else(default_data_dir);
            run_doctor(
                &cfg,
                config_override.as_deref(),
                &data_dir,
                &workspace,
                json_out,
            )
        }
        Some(Commands::Run(args)) => {
            let opts = build_launch_options_from_run(&args)?;
            // Dropping the turn kills the shell commands that it runs.
            tokio::select! {
                biased;
                message = interrupted() => Err(message),
                result = run_single_turn(&cfg, opts, &args.prompt, json_out) => result,
            }
        }
        Some(Commands::Providers) => run_providers_cmd(&cfg, json_out),
        Some(Commands::Bedrock { command }) => match command {
            BedrockCommands::Models { region, profile } => {
                run_bedrock_models_cmd(region.as_deref(), profile.as_deref(), json_out).await
            }
        },
        Some(Commands::Tools) => run_tools_cmd(json_out),
        Some(Commands::Memory { command }) => match command {
            MemoryCommands::Status {
                workspace,
                data_dir,
                backend,
                scope,
            } => {
                let explicit_data_dir = data_dir.is_some();
                let dir = data_dir.unwrap_or_else(default_data_dir);
                let choice = parse_optional_memory(backend.as_deref())?.unwrap_or(cfg.memory);
                let resolved_scope =
                    resolve_memory_scope(workspace, &dir, explicit_data_dir, scope.as_deref())?;
                run_memory_cmd(&dir, choice, &resolved_scope, None, 10, json_out)
            }
            MemoryCommands::Recall {
                query,
                limit,
                workspace,
                data_dir,
                backend,
                scope,
            } => {
                let explicit_data_dir = data_dir.is_some();
                let dir = data_dir.unwrap_or_else(default_data_dir);
                let choice = parse_optional_memory(backend.as_deref())?.unwrap_or(cfg.memory);
                let resolved_scope =
                    resolve_memory_scope(workspace, &dir, explicit_data_dir, scope.as_deref())?;
                run_memory_cmd(&dir, choice, &resolved_scope, Some(&query), limit, json_out)
            }
        },
        Some(Commands::Beads(args)) => {
            let workspace = args.workspace.unwrap_or_else(default_workspace);
            let action = match args.command {
                BeadsSubcommands::List => BeadsAction::List,
                BeadsSubcommands::Ready => BeadsAction::Ready,
                BeadsSubcommands::Add {
                    title,
                    priority,
                    actor,
                } => BeadsAction::Add {
                    title,
                    priority,
                    actor: default_actor(actor),
                },
                BeadsSubcommands::Claim { id, actor } => BeadsAction::Claim {
                    id,
                    actor: default_actor(actor),
                },
                BeadsSubcommands::Close { id, reason } => BeadsAction::Close { id, reason },
                BeadsSubcommands::Dep { child, blocker } => BeadsAction::Dep { child, blocker },
            };
            run_beads_cmd(&workspace, action, json_out)
        }
        Some(Commands::Acp(args)) => dispatch_acp(cfg, args).await,
        Some(Commands::Store { command }) => match command {
            StoreCommands::InitDev {
                store_dir,
                key_out,
                pubkey_out,
                trust_root,
            } => run_store_init_dev(&store_dir, &key_out, &pubkey_out, &trust_root, json_out),
            StoreCommands::PublishDev {
                store_dir,
                key_file,
                trust_root,
                manifest,
                binary,
            } => run_store_publish_dev(
                &store_dir,
                &key_file,
                &trust_root,
                &manifest,
                &binary,
                json_out,
            ),
            StoreCommands::Grant {
                data_dir,
                store_root,
                pubkey,
                repo_url,
                bootstrap_root,
                offline,
                trust_root,
                module,
                version,
                context,
            } => {
                let dir = data_dir.unwrap_or_else(default_data_dir);
                run_store_grant(
                    &dir,
                    store_root.as_deref(),
                    pubkey.as_deref(),
                    repo_url.as_deref(),
                    bootstrap_root.as_deref(),
                    offline,
                    &trust_root,
                    &module,
                    version.as_deref(),
                    &context,
                    json_out,
                )
                .await
            }
            StoreCommands::Install {
                module_id,
                data_dir,
                store_root,
                pubkey,
                trust_root,
                version,
                context,
                allow_ungranted,
            } => {
                let dir = data_dir.unwrap_or_else(default_data_dir);
                run_store_install(
                    &module_id,
                    &dir,
                    &store_root,
                    &pubkey,
                    &trust_root,
                    version.as_deref(),
                    &context,
                    allow_ungranted,
                    json_out,
                )
                .await
            }
            StoreCommands::Verify {
                module_id,
                data_dir,
                context,
            } => {
                let dir = data_dir.unwrap_or_else(default_data_dir);
                run_store_verify(&module_id, &dir, &context, json_out)
            }
            StoreCommands::Profile { data_dir, context } => {
                let dir = data_dir.unwrap_or_else(default_data_dir);
                run_profile_show(&dir, &context, json_out)
            }
        },
        Some(Commands::Session { command }) => match command {
            SessionCommands::List {
                data_dir,
                limit,
                offset,
            } => {
                let dir = data_dir.unwrap_or_else(default_data_dir);
                run_session_list(&dir, limit, offset, json_out).await
            }
            SessionCommands::ImportV3 {
                data_dir,
                jsonl,
                session_id,
            } => {
                let dir = data_dir.unwrap_or_else(default_data_dir);
                run_session_import_v3(&dir, &jsonl, session_id, json_out)
            }
            SessionCommands::ExportV4 {
                data_dir,
                session_id,
                out,
            } => {
                let dir = data_dir.unwrap_or_else(default_data_dir);
                run_session_export_v4(&dir, session_id, out.as_deref(), json_out)
            }
            SessionCommands::ImportV4 { data_dir, jsonl } => {
                let dir = data_dir.unwrap_or_else(default_data_dir);
                run_session_import_v4(&dir, &jsonl, json_out)
            }
            SessionCommands::Move {
                source_db,
                dest_db,
                coordinator_db,
                session_id,
                tx_id,
                source_node_id,
                dest_node_id,
                new_writer_id,
            } => run_session_move(
                &source_db,
                &dest_db,
                &coordinator_db,
                session_id,
                tx_id,
                source_node_id,
                dest_node_id,
                new_writer_id,
                json_out,
            ),
            SessionCommands::RecoverMove {
                source_db,
                dest_db,
                coordinator_db,
                tx_id,
                fallback_writer_id,
            } => run_session_recover_move(
                &source_db,
                &dest_db,
                &coordinator_db,
                tx_id,
                fallback_writer_id,
                json_out,
            ),
        },
        Some(Commands::Daemon { command }) => match command {
            DaemonCommands::Serve { socket } => run_daemon_serve(&socket, json_out).await,
            DaemonCommands::Ping { socket } => run_daemon_ping(&socket, json_out).await,
        },
        Some(Commands::Build(args)) => run_build_profile(
            &args.profile,
            &args.output,
            args.tcb_opt_in.as_deref(),
            args.compile,
            args.release,
            args.cargo_target_dir,
            args.signing_key_file.as_deref(),
            json_out,
        ),
    }
}

#[cfg_attr(
    not(feature = "frontend-tui"),
    expect(
        clippy::print_stdout,
        clippy::unused_async,
        reason = "without the terminal UI this prints a summary and awaits nothing"
    )
)]
async fn dispatch_bare_default(
    cfg: OmsNextConfig,
    config_path: Option<PathBuf>,
    json_out: bool,
) -> OmsResult<()> {
    #[cfg(feature = "frontend-tui")]
    {
        let _ = json_out;
        dispatch_tui(cfg, config_path, TuiArgs::default()).await
    }

    #[cfg(not(feature = "frontend-tui"))]
    {
        let _ = (cfg, config_path);
        let compiled = oms_next::modules::compiled_module_features();
        if json_out {
            let payload = serde_json::json!({
                "version": format!("oms-next {}", env!("CARGO_PKG_VERSION")),
                "headless": true,
                "compiled_modules": compiled,
                "hint": "Run `oms-next init` or `oms-next module enable frontend-tui --apply` to enable the interactive TUI."
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&payload)
                    .map_err(|error| format!("failed serializing JSON output: {error}"))?
            );
        } else {
            println!(
                "oms-next {} (headless lean build — {} opt-in module(s) compiled)",
                env!("CARGO_PKG_VERSION"),
                compiled.len()
            );
            if !compiled.is_empty() {
                println!("  compiled: {}", compiled.join(", "));
            }
            println!();
            println!("Quick commands:");
            println!(
                "  oms-next init                                # Pick your modules & save config"
            );
            println!(
                "  oms-next doctor                              # Check Verus kernels, confinement & providers"
            );
            println!(
                "  oms-next module enable frontend-tui --apply  # Add the 1:1 oh-my-soup interactive TUI"
            );
            println!(
                "  oms-next run \"<prompt>\"                      # Execute a durable turn headlessly"
            );
        }
        Ok(())
    }
}

#[cfg_attr(
    not(feature = "frontend-tui"),
    expect(
        clippy::unused_async,
        reason = "the function awaits only when this module is compiled in"
    )
)]
async fn dispatch_tui(
    cfg: OmsNextConfig,
    config_path: Option<PathBuf>,
    args: TuiArgs,
) -> OmsResult<()> {
    #[cfg(feature = "frontend-tui")]
    {
        let opts = build_launch_options_from_tui(&args)?;
        oms_next::tui::run_interactive_tui(
            cfg,
            config_path,
            opts,
            args.offline,
            args.theme,
            args.shape,
        )
        .await
    }

    #[cfg(not(feature = "frontend-tui"))]
    {
        let _ = (cfg, config_path, args);
        Err(oms_next::modules::format_enable_hint("frontend-tui", None))
    }
}

#[cfg_attr(
    not(feature = "frontend-acp"),
    expect(
        clippy::unused_async,
        reason = "the function awaits only when this module is compiled in"
    )
)]
async fn dispatch_acp(cfg: OmsNextConfig, args: AcpArgs) -> OmsResult<()> {
    #[cfg(feature = "frontend-acp")]
    {
        let opts = build_launch_options_from_acp(&args)?;
        oms_next::acp::run_acp_stdio_server(cfg, opts).await
    }

    #[cfg(not(feature = "frontend-acp"))]
    {
        let _ = (cfg, args);
        Err(oms_next::modules::format_enable_hint("frontend-acp", None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_flag_accepts_max_and_rejects_unknown_levels() {
        assert_eq!(
            parse_optional_effort(Some("max")),
            Ok(Some("max".to_owned()))
        );
        let error = parse_optional_effort(Some("maximum")).unwrap_err();
        assert!(error.contains("`max`"), "{error}");
    }
}
