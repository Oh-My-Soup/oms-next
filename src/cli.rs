//! Command line of `oms-next`. The doc comments are the help text.

use std::{ffi::OsString, num::NonZeroU64, path::PathBuf};

use clap::{Args, CommandFactory as _, Parser, Subcommand, error::ErrorKind};

#[derive(Debug, Parser)]
#[command(
    name = "oms-next",
    version,
    about = "OMS v2 (oms-next) — lean-by-default, formally verified, pick-your-own-modules Rust coding agent"
)]
pub(crate) struct Cli {
    /// Emit machine-readable JSON output on stdout.
    #[arg(long, global = true)]
    pub(crate) json: bool,

    /// Path to a custom secret-free `config.toml` (defaults to `~/.config/oms-next/config.toml`).
    #[arg(long, global = true)]
    pub(crate) config: Option<PathBuf>,

    /// The options of `tui` also work without that command.
    #[command(
        flatten,
        next_help_heading = "Terminal UI options, also for `oms-next tui`"
    )]
    pub(crate) tui: Option<TuiArgs>,

    #[command(subcommand)]
    pub(crate) command: Option<Commands>,
}

impl Cli {
    /// Read the command line of this program. A mistake, `--help` and `--version` end the program.
    pub(crate) fn from_command_line() -> Self {
        Self::from_args(std::env::args_os()).unwrap_or_else(|error| error.exit())
    }

    fn from_args(args: impl IntoIterator<Item = OsString>) -> Result<Self, clap::Error> {
        let cli = Self::try_parse_from(args)?;
        // Otherwise `oms-next --tools none run …` would run with all tools.
        if cli.tui.is_some() && cli.command.is_some() {
            return Err(Self::command().error(
                ErrorKind::ArgumentConflict,
                "options of the terminal UI cannot stand in front of a command. Put the options of a command behind it, for example `oms-next run --model <MODEL> <PROMPT>`",
            ));
        }
        Ok(cli)
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum Commands {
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
    /// List all 10 opt-in LLM providers and their compile/credential status.
    Providers,
    /// Inspect encrypted `oms-auth` (`agent.db`) credentials and multi-account status.
    Auth {
        #[command(subcommand)]
        command: AuthCommands,
    },
    /// Amazon Bedrock control-plane utilities (live model & inference profile discovery; requires `provider-bedrock`).
    Bedrock {
        #[command(subcommand)]
        command: BedrockCommands,
    },
    /// List all 13 opt-in tool packs (compiled vs dynamically store-installable).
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
    expect(
        dead_code,
        reason = "the options are read only when the terminal UI is compiled in"
    )
)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each one is an option of its own"
)]
pub(crate) struct TuiArgs {
    /// Workspace root directory (defaults to current working directory).
    #[arg(long)]
    pub(crate) workspace: Option<PathBuf>,
    /// Local OMS host data directory (defaults to `~/.local/share/oms-next`).
    #[arg(long)]
    pub(crate) data_dir: Option<PathBuf>,
    /// Go on with the most recent session, if possible one of this workspace.
    #[arg(short = 'c', long = "continue", conflicts_with_all = ["resume", "session_id"])]
    pub(crate) continue_last: bool,
    /// Go on with this session. Without an ID, choose one from a list.
    #[arg(
        short = 'r',
        long,
        value_name = "SESSION_ID",
        conflicts_with = "session_id"
    )]
    #[expect(
        clippy::option_option,
        reason = "clap tells an option without a value apart from no option"
    )]
    pub(crate) resume: Option<Option<NonZeroU64>>,
    /// Numeric non-zero session ID (resumes if it already exists).
    #[arg(long)]
    pub(crate) session_id: Option<NonZeroU64>,
    /// Provider override (`openai`, `anthropic`, `google`, `bedrock`, `ollama`, `azure`, `vertex`, `openrouter`, `xai`, `copilot`).
    #[arg(long)]
    pub(crate) provider: Option<String>,
    /// Model selector override (`provider/model[:effort]` or bare model ID).
    #[arg(long)]
    pub(crate) model: Option<String>,
    /// Thinking/reasoning effort override (`off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`).
    #[arg(long)]
    pub(crate) effort: Option<String>,
    /// Custom provider endpoint URL override.
    #[arg(long)]
    pub(crate) endpoint: Option<String>,
    /// Built-in tool pack preset (`standard`, `safe`, `full`, `none`, or comma-separated tool names).
    #[arg(long)]
    pub(crate) tools: Option<String>,
    /// Memory backend override (`mnemopi`, `local`, `off`).
    #[arg(long)]
    pub(crate) memory: Option<String>,
    /// Trajectory observer override (`observational`, `off`).
    #[arg(long)]
    pub(crate) observer: Option<String>,
    /// Execution mode override (`normal`, `plan`, `explore`).
    #[arg(long)]
    pub(crate) mode: Option<String>,
    /// Installed verified confined store module ID(s) to load (repeatable).
    #[arg(long = "module")]
    pub(crate) modules: Vec<String>,
    /// Built-in TUI theme (`dark`, `light`, `alabaster`, `amethyst`).
    #[arg(long)]
    pub(crate) theme: Option<String>,
    /// Built-in composer frame shape (`band`, `box`, `claude`, `pi`, `borderless`, `rule`, `field`, `rail`).
    #[arg(long)]
    pub(crate) shape: Option<String>,
    /// Let other machines join the swarm at this address (`host:port`). Without it no port is open.
    #[arg(long, value_name = "ADDR", conflicts_with = "mesh_control_plane")]
    pub(crate) mesh_listen: Option<String>,
    /// Join the mesh with its control plane at this address (`host:port`). The first time, `OMS_MESH_INVITE` must hold an invitation.
    #[arg(long, value_name = "ADDR")]
    pub(crate) mesh_control_plane: Option<String>,
    /// Name of this machine in the mesh.
    #[arg(long, value_name = "NAME")]
    pub(crate) mesh_node_name: Option<String>,
    /// Answer yes to every approval request, also for restricted paths.
    #[arg(long)]
    pub(crate) auto_approve: bool,
    /// Never ask for approval, except for restricted paths. Wins over `approval_mode` in the config.
    #[arg(long)]
    pub(crate) yolo: bool,
    /// Run graphical TUI offline without requiring live provider credentials.
    #[arg(long)]
    pub(crate) offline: bool,
    /// Optional `~/.oms/agent` legacy catalog directory override.
    #[arg(long)]
    pub(crate) oms_agent_dir: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub(crate) struct InitArgs {
    /// Non-interactive mode using CLI flags or lean defaults.
    #[arg(long, short = 'y', visible_alias = "non-interactive")]
    pub(crate) yes: bool,
    /// Immediately rebuild & install `~/.local/bin/oms-next` with the selected modules.
    #[arg(long)]
    pub(crate) apply: bool,
    /// Build optimized release binary when `--apply` is set.
    #[arg(long)]
    pub(crate) release: bool,
    /// Comma-separated modules or Cargo features to enable (e.g. `tui,anthropic,files,mnemopi`).
    #[arg(long)]
    pub(crate) modules: Option<String>,
    /// Default provider ID to save in config.toml.
    #[arg(long)]
    pub(crate) provider: Option<String>,
    /// Default model selector to save in config.toml.
    #[arg(long)]
    pub(crate) model: Option<String>,
    /// Default TUI theme (`dark`, `light`, `alabaster`, `amethyst`).
    #[arg(long)]
    pub(crate) theme: Option<String>,
    /// Default composer shape (`band`, `box`, `claude`, `pi`, `borderless`, `rule`, `field`, `rail`).
    #[arg(long)]
    pub(crate) shape: Option<String>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum ModuleCommands {
    /// List all 30 opt-in modules with compile-time and profile status.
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
pub(crate) struct DoctorArgs {
    /// Workspace directory to inspect (defaults to current working directory).
    #[arg(long)]
    pub(crate) workspace: Option<PathBuf>,
    /// Local OMS host data directory (defaults to `~/.local/share/oms-next`).
    #[arg(long)]
    pub(crate) data_dir: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub(crate) struct RunArgs {
    /// User prompt text to execute.
    pub(crate) prompt: String,
    /// Workspace root directory (defaults to current working directory).
    #[arg(long)]
    pub(crate) workspace: Option<PathBuf>,
    /// Local OMS host data directory (defaults to `~/.local/share/oms-next`).
    #[arg(long)]
    pub(crate) data_dir: Option<PathBuf>,
    /// Go on with the most recent session, if possible one of this workspace.
    #[arg(short = 'c', long = "continue", conflicts_with = "session_id")]
    pub(crate) continue_last: bool,
    /// Numeric non-zero session ID (resumes if it already exists).
    #[arg(long)]
    pub(crate) session_id: Option<NonZeroU64>,
    /// Provider override.
    #[arg(long)]
    pub(crate) provider: Option<String>,
    /// Model selector override.
    #[arg(long)]
    pub(crate) model: Option<String>,
    /// Thinking/reasoning effort override (`off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`).
    #[arg(long)]
    pub(crate) effort: Option<String>,
    /// Custom provider endpoint URL override.
    #[arg(long)]
    pub(crate) endpoint: Option<String>,
    /// Tool pack preset (`standard`, `safe`, `full`, `none`, or comma-separated tool names).
    #[arg(long)]
    pub(crate) tools: Option<String>,
    /// Memory backend override (`mnemopi`, `local`, `off`).
    #[arg(long)]
    pub(crate) memory: Option<String>,
    /// Trajectory observer override (`observational`, `off`).
    #[arg(long)]
    pub(crate) observer: Option<String>,
    /// Execution mode override (`normal`, `plan`, `explore`).
    #[arg(long)]
    pub(crate) mode: Option<String>,
    /// Installed verified confined store module ID(s) to load (repeatable).
    #[arg(long = "module")]
    pub(crate) modules: Vec<String>,
    /// Answer yes to every approval request, also for restricted paths.
    #[arg(long)]
    pub(crate) auto_approve: bool,
    /// Never ask for approval. Restricted paths are refused, because nobody can be asked. Wins over `approval_mode` in the config.
    #[arg(long)]
    pub(crate) yolo: bool,
    /// Optional `~/.oms/agent` legacy catalog directory override.
    #[arg(long)]
    pub(crate) oms_agent_dir: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum AuthCommands {
    /// Show encrypted credential store (`agent.db`) status without revealing any secrets.
    Status {
        /// Local OMS host data directory (defaults to configured `data_dir` or `~/.local/share/oms-next`).
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// List non-secret metadata for active credentials stored in `agent.db` (requires `auth`).
    List {
        /// Local OMS host data directory (defaults to configured `data_dir` or `~/.local/share/oms-next`).
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Optional provider filter (e.g. `anthropic`, `github-copilot`, `openai-codex`).
        #[arg(long)]
        provider: Option<String>,
    },
    /// Authenticate with a provider using OAuth 2.0 (PKCE or Device Code) and save encrypted tokens in `agent.db` (requires `auth`).
    Login {
        /// Provider identifier (`anthropic`, `openai-codex`/`codex`, `github-copilot`/`copilot`, `google`, `openrouter`, `xai`).
        provider: String,
        /// Local OMS host data directory (defaults to configured `data_dir` or `~/.local/share/oms-next`).
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Optional loopback callback port override for PKCE login flows (`0` selects an ephemeral port).
        #[arg(long)]
        callback_port: Option<u16>,
    },
    /// Store an encrypted API key in `agent.db` read from `--api-key-env` or standard input (requires `auth`).
    Add {
        /// Provider identifier (e.g. `openai`, `anthropic`, `google`, `openrouter`, `xai`).
        provider: String,
        /// Local OMS host data directory (defaults to configured `data_dir` or `~/.local/share/oms-next`).
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Environment variable holding the API key (reads one line from stdin when omitted).
        #[arg(long)]
        api_key_env: Option<String>,
        /// Optional non-secret label for the stored credential.
        #[arg(long)]
        label: Option<String>,
    },
    /// Permanently remove a stored credential from `agent.db` by its numeric ID (requires `auth`).
    Remove {
        /// Numeric credential ID reported by `oms-next auth list`.
        id: u64,
        /// Local OMS host data directory (defaults to configured `data_dir` or `~/.local/share/oms-next`).
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum BedrockCommands {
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
pub(crate) enum MemoryCommands {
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
    /// Delete everything that memory keeps for a scope, in all backends. Conversations stay.
    Forget {
        /// Workspace directory used to resolve project memory scope (defaults to current working directory).
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Local OMS host data directory.
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Explicit memory scope override (`user` or `project`).
        #[arg(long)]
        scope: Option<String>,
        /// Confirm the deletion. Without this option nothing is deleted.
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

#[derive(Debug, Args)]
pub(crate) struct BeadsArgs {
    /// Workspace directory containing `.beads/oms-beads.sqlite` (defaults to current working directory).
    #[arg(long, global = true)]
    pub(crate) workspace: Option<PathBuf>,

    #[command(subcommand)]
    pub(crate) command: BeadsSubcommands,
}

#[derive(Debug, Subcommand)]
pub(crate) enum BeadsSubcommands {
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
    expect(
        dead_code,
        reason = "the options are read only when the ACP server is compiled in"
    )
)]
pub(crate) struct AcpArgs {
    /// Workspace root directory (defaults to current working directory).
    #[arg(long)]
    pub(crate) workspace: Option<PathBuf>,
    /// Local OMS host data directory (defaults to `~/.local/share/oms-next`).
    #[arg(long)]
    pub(crate) data_dir: Option<PathBuf>,
    /// Provider override.
    #[arg(long)]
    pub(crate) provider: Option<String>,
    /// Model selector override.
    #[arg(long)]
    pub(crate) model: Option<String>,
    /// Tool pack preset (`standard`, `safe`, `full`, `none`, or comma-separated tool names).
    #[arg(long)]
    pub(crate) tools: Option<String>,
    /// Memory backend override (`mnemopi`, `local`, `off`).
    #[arg(long)]
    pub(crate) memory: Option<String>,
    /// Answer yes to every approval request, also for restricted paths.
    #[arg(long)]
    pub(crate) auto_approve: bool,
    /// Optional `~/.oms/agent` legacy catalog directory override.
    #[arg(long)]
    pub(crate) oms_agent_dir: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum StoreCommands {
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
        /// Target triple the binary was built for. Default: the target of this program.
        #[arg(long, value_name = "TRIPLE")]
        target: Option<String>,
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
    /// Withdraw every grant of a module in a context, also for sessions that are running.
    Revoke {
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        module: String,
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
pub(crate) enum SessionCommands {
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
pub(crate) enum DaemonCommands {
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
pub(crate) struct BuildArgs {
    /// Path to declarative static profile specification (`oms-profile.toml`).
    #[arg(long)]
    pub(crate) profile: PathBuf,
    /// Destination directory for generated Cargo crate and `TCB_BUILD_ATTESTATION.json`.
    #[arg(long, visible_alias = "output-dir")]
    pub(crate) output: PathBuf,
    /// Optional explicit operator TCB approval manifest (`tcb-opt-in.toml`).
    #[arg(long)]
    pub(crate) tcb_opt_in: Option<PathBuf>,
    /// Invoke `cargo build` on the generated profile crate.
    #[arg(long)]
    pub(crate) compile: bool,
    /// Compile with `--release` when `--compile` is enabled.
    #[arg(long)]
    pub(crate) release: bool,
    /// Optional explicit `CARGO_TARGET_DIR` when `--compile` is enabled.
    #[arg(long)]
    pub(crate) cargo_target_dir: Option<PathBuf>,
    /// Optional path to a 32-byte hex Ed25519 secret signing key file to sign the attestation.
    #[arg(long)]
    pub(crate) signing_key_file: Option<PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> Result<Cli, clap::Error> {
        let args = std::iter::once("oms-next").chain(line.split_whitespace());
        Cli::from_args(args.map(OsString::from))
    }

    /// The options of the terminal UI in `line`, with or without `tui` in front.
    fn tui_args(line: &str) -> TuiArgs {
        let cli = parse(line).unwrap_or_else(|error| panic!("{line}: {error}"));
        match (cli.tui, cli.command) {
            (Some(args), None) | (None, Some(Commands::Tui(args))) => args,
            other => panic!("{line}: {other:?}"),
        }
    }

    #[test]
    fn terminal_ui_options_work_with_and_without_the_command() {
        for command in ["", "tui "] {
            let args = |options: &str| tui_args(&format!("{command}{options}"));
            assert!(args("--yolo").yolo);
            assert!(args("--auto-approve").auto_approve);
            assert!(args("--offline").offline);
            assert_eq!(
                args("--mesh-listen 0.0.0.0:7700 --mesh-node-name desk").mesh_listen,
                Some("0.0.0.0:7700".to_owned())
            );
            let joining = args("--mesh-control-plane hub:7700");
            assert_eq!(joining.mesh_control_plane, Some("hub:7700".to_owned()));
            for options in ["-c", "--continue"] {
                assert!(args(options).continue_last, "{options}");
            }
            for options in ["-r", "--resume"] {
                assert_eq!(args(options).resume, Some(None), "{options}");
            }
            for options in ["-r 3", "-r3", "--resume 3", "--resume=3"] {
                assert_eq!(args(options).resume, Some(NonZeroU64::new(3)), "{options}");
            }
            let args = args("-r --yolo --model openai/gpt-5:high --tools none --module oms/x");
            assert_eq!(args.resume, Some(None));
            assert!(args.yolo);
            assert_eq!(args.model.as_deref(), Some("openai/gpt-5:high"));
            assert_eq!(args.modules, ["oms/x"]);
            assert_eq!(args.session_id, None);
        }
        let cli = parse("-c --config used.toml --json").unwrap();
        assert!(cli.tui.unwrap().continue_last && cli.json);
        assert_eq!(cli.config, Some(PathBuf::from("used.toml")));
        assert!(parse("").unwrap().tui.is_none());
    }

    #[test]
    fn every_command_still_works_with_its_own_options() {
        for line in [
            "tui",
            "init --yes --modules tui,files --provider openai --model gpt-5 --theme dark",
            "module list",
            "module enable files --apply",
            "doctor --workspace . --data-dir data",
            "run hello --yolo --model gpt-5 --session-id 4 --module oms/x",
            "run -c hello",
            "providers",
            "auth status",
            "auth list --provider openai-codex",
            "auth login openai-codex --callback-port 0",
            "auth add anthropic --api-key-env ANTHROPIC_API_KEY --label work",
            "auth remove 1",
            "bedrock models --region us-east-1",
            "tools",
            "memory recall word --limit 3 --workspace .",
            "memory forget -y",
            "beads --workspace . ready",
            "acp --workspace . --tools none --auto-approve",
            "store profile --context user",
            "session list --limit 5",
            "session export-v4 --session-id 1",
            "daemon ping --socket s",
            "build --profile p.toml --output out --release",
            "--config used.toml --json run hello",
            "run hello --json --config used.toml",
        ] {
            let cli = parse(line).unwrap_or_else(|error| panic!("{line}: {error}"));
            assert!(cli.command.is_some() && cli.tui.is_none(), "{line}");
        }
    }

    #[test]
    fn options_that_would_be_ignored_or_contradict_each_other_are_refused() {
        for (line, kind) in [
            // `run` would not get these options.
            ("--tools none run hello", ErrorKind::ArgumentConflict),
            ("--yolo tui", ErrorKind::ArgumentConflict),
            ("-c doctor", ErrorKind::ArgumentConflict),
            ("-c -r", ErrorKind::ArgumentConflict),
            (
                "--mesh-listen 127.0.0.1:0 --mesh-control-plane hub:1",
                ErrorKind::ArgumentConflict,
            ),
            (
                "run --mesh-listen 127.0.0.1:0 hello",
                ErrorKind::UnknownArgument,
            ),
            ("-c --session-id 3", ErrorKind::ArgumentConflict),
            ("tui -r 3 --session-id 3", ErrorKind::ArgumentConflict),
            ("run -c --session-id 3 hello", ErrorKind::ArgumentConflict),
            ("-r 0", ErrorKind::ValueValidation),
            ("-r run", ErrorKind::ValueValidation),
            ("--session-id 0", ErrorKind::ValueValidation),
            ("run --session-id 0 hello", ErrorKind::ValueValidation),
            ("frobnicate", ErrorKind::InvalidSubcommand),
            ("run --theme dark hello", ErrorKind::UnknownArgument),
        ] {
            let error = parse(line).expect_err(line);
            assert_eq!(error.kind(), kind, "{line}: {error}");
        }
    }
}
