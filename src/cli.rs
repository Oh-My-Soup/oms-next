//! Command line of `oms-next`. The doc comments are the help text.

pub(crate) mod admin_args;
pub(crate) mod ext_args;

use std::{ffi::OsString, num::NonZeroU64, path::PathBuf};

use clap::{Args, CommandFactory as _, Parser, Subcommand, error::ErrorKind};

use self::{
    admin_args::{
        BuildArgs, DaemonCommands, GcArgs, MvArgs, PsArgs, SessionCommands, StoreCommands,
    },
    ext_args::{
        A2aArgs, AnonymizeArgs, ArchiveArgs, CommitArgs, ExportHtmlArgs, ImportArgs, JobsArgs,
        ScheduleArgs, SecretsArgs, ServiceArgs, SkillsArgs, StatsArgs, ToksArgs, TtsrArgs,
        UpdateArgs, WorktreeArgs,
    },
};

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

    /// Isolated runtime profile name (also read from `OMS_PROFILE`; stores config and data under `profiles/<name>`).
    #[arg(long)]
    pub(crate) profile: Option<String>,

    /// Emit a shell wrapper function alias targeting `--profile` (or `OMS_PROFILE`) and exit.
    #[arg(long, value_name = "ALIAS")]
    pub(crate) alias: Option<String>,

    /// Shell dialect for `--alias` (`bash`, `zsh`, `fish`, `powershell`; auto-detected when omitted).
    #[arg(long = "alias-shell", value_name = "SHELL")]
    pub(crate) alias_shell: Option<String>,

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
    Tui(Box<TuiArgs>),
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
    Run(Box<RunArgs>),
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
    /// List all 20 opt-in tool packs (compiled vs dynamically store-installable).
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
    /// Run the headless JSON-line RPC stdio server (requires `frontend-rpc`; also `--mode rpc`).
    Rpc(RpcArgs),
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
    /// Inspect and control supervised background process units hosted by `oms-daemon`.
    Ps(PsArgs),
    /// Sweep unreferenced blobs, strip old replay payloads, prune stale sessions, and checkpoint WAL.
    Gc(GcArgs),
    /// Relocate a project workspace and atomically re-scope its sessions and memories.
    Mv(MvArgs),
    /// Assemble (and optionally compile) a deterministic custom static profile binary with TCB attestation.
    Build(BuildArgs),
    /// Manage isolated runtime profiles and shell wrapper aliases.
    Profile {
        #[command(subcommand)]
        command: ProfileCommands,
    },
    /// Generate shell completion scripts for `bash`, `zsh`, `fish`, or `powershell`.
    Completions {
        /// Target shell (`bash`, `zsh`, `fish`, or `powershell`).
        shell: String,
    },
    /// Dynamic completion helper invoked by generated shell completion scripts.
    #[command(name = "__complete", hide = true)]
    Complete {
        /// Command line words typed after `oms-next`.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        words: Vec<String>,
    },
    /// Show durable session usage rollups and non-secret provider account quota status.
    Usage {
        /// Local OMS host data directory.
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Optional provider filter (e.g. `anthropic`, `openai`).
        #[arg(long)]
        provider: Option<String>,
    },
    /// Manage isolated Git worktrees and `CoW` snapshot sandboxes (requires `worktree`).
    #[command(visible_alias = "wt")]
    Worktree(WorktreeArgs),
    /// Inspect Git/Jujutsu status and lint or apply Conventional Commits (requires `tool-git`).
    Commit(CommitArgs),
    /// Inspect background async-job subsystem status (requires `async-jobs`).
    Jobs(JobsArgs),
    /// List or cancel crash-safe scheduled prompts (requires `async-jobs`).
    Schedule(ScheduleArgs),
    /// Manage encrypted `@s:<name>` user secrets and scan workspaces (requires `secrets`).
    Secrets(SecretsArgs),
    /// Query durable usage rollups and render self-contained HTML/SVG dashboards (requires `stats`).
    Stats(StatsArgs),
    /// Count BPE tokens and estimate costs offline for a file or stdin (requires `stats`).
    Toks(ToksArgs),
    /// List and test TTSR (Time-Traveling Stream Rules) rules (requires `middleware-core`).
    Ttsr(TtsrArgs),
    /// Import external Claude Code, Codex, or Antigravity transcripts (requires `session-ops`).
    Import(ImportArgs),
    /// Export a durable session to a self-contained offline HTML viewer (requires `session-ops`).
    ExportHtml(ExportHtmlArgs),
    /// Deterministically anonymize a JSONL transcript for safe sharing (requires `session-ops`).
    Anonymize(AnonymizeArgs),
    /// Index and search transcripts in a SQLite FTS5 archive (requires `session-ops`).
    Archive(ArchiveArgs),
    /// Generate persistent service unit files (`systemd`, `launchd`, `WinSW`; requires `session-ops`).
    Service(ServiceArgs),
    /// Inspect installation ownership and check GitHub Releases for updates (requires `session-ops`).
    Update(UpdateArgs),
    /// Manage local and verified skill bundles under the confined skills registry (requires `session-ops`).
    Skills(SkillsArgs),
    /// Run `Agent2Agent` (A2A) v1.0.1 + v0.3.0 client, server, or OMS mesh bridge commands (requires `a2a`).
    #[command(disable_help_flag = true)]
    A2a(A2aArgs),
}

#[derive(Debug, Subcommand)]
pub(crate) enum ProfileCommands {
    /// List discovered isolated runtime profiles.
    List,
    /// Print a shell wrapper function binding `<alias>` to `OMS_PROFILE=<profile> oms-next`.
    Alias {
        /// Shell function / alias name (e.g. `oms-work`).
        alias: String,
        /// Target runtime profile name (defaults to `--profile` / `OMS_PROFILE`).
        #[arg(long)]
        profile: Option<String>,
        /// Target shell (`bash`, `zsh`, `fish`, or `powershell`; auto-detected when omitted).
        #[arg(long)]
        shell: Option<String>,
    },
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
    /// Named model preset defined under `[model_presets.<name>]` in `config.toml`.
    #[arg(long)]
    pub(crate) preset: Option<String>,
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
    /// Execution mode override (`normal`, `plan`, `explore`, `goal`, `prewalk`, or `rpc`).
    #[arg(long)]
    pub(crate) mode: Option<String>,
    /// Start in autonomous Goal Mode with this objective.
    #[arg(long)]
    pub(crate) goal: Option<String>,
    /// Start in one-shot Prewalk mode (read-only planning pass before approved execution).
    #[arg(long)]
    pub(crate) prewalk: bool,
    /// Optional Goal Mode wall-clock budget (e.g. `15m`, `1h`).
    #[arg(long)]
    pub(crate) max_time: Option<String>,
    /// Optional Goal Mode USD cost warning threshold (e.g. `1.50`).
    #[arg(long)]
    pub(crate) warn_cost: Option<String>,
    /// Optional Goal Mode hard USD cost limit (e.g. `5.00`).
    #[arg(long)]
    pub(crate) max_cost: Option<String>,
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
    /// List all 44 opt-in modules with compile-time and profile status.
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
#[expect(
    clippy::struct_excessive_bools,
    reason = "each boolean flag is an independent CLI option"
)]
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
    /// Named model preset defined under `[model_presets.<name>]` in `config.toml`.
    #[arg(long)]
    pub(crate) preset: Option<String>,
    /// Isolated runtime profile name override.
    #[arg(long)]
    pub(crate) profile: Option<String>,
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
    /// Execution mode override (`normal`, `plan`, `explore`, `goal`, `prewalk`, or `rpc`).
    #[arg(long)]
    pub(crate) mode: Option<String>,
    /// Start in autonomous Goal Mode with this objective.
    #[arg(long)]
    pub(crate) goal: Option<String>,
    /// Start in one-shot Prewalk mode (read-only planning pass before approved execution).
    #[arg(long)]
    pub(crate) prewalk: bool,
    /// Optional Goal Mode wall-clock budget (e.g. `15m`, `1h`).
    #[arg(long)]
    pub(crate) max_time: Option<String>,
    /// Optional Goal Mode USD cost warning threshold (e.g. `1.50`).
    #[arg(long)]
    pub(crate) warn_cost: Option<String>,
    /// Optional Goal Mode hard USD cost limit (e.g. `5.00`).
    #[arg(long)]
    pub(crate) max_cost: Option<String>,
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
        /// Provider identifier (`anthropic`, `openai-codex`/`codex`, `github-copilot`/`copilot`, `openrouter`, `xai`).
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

#[derive(Debug, Args)]
#[cfg_attr(
    not(feature = "frontend-rpc"),
    expect(
        dead_code,
        reason = "the options are read only when the RPC server is compiled in"
    )
)]
pub(crate) struct RpcArgs {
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
            (Some(args), None) => args,
            (None, Some(Commands::Tui(args))) => *args,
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
            "rpc --workspace . --tools none --auto-approve",
            "store profile --context user",
            "store discover --store-root store --pubkey pub.hex --trust-root tr",
            "store uninstall oms/demo --context user",
            "store upgrade oms/demo --store-root store --pubkey pub.hex --trust-root tr",
            "session list --limit 5",
            "session export-v4 --session-id 1",
            "session pack --session-id 1 --out s.oms",
            "session unpack --archive s.oms",
            "session lease --session-id 1",
            "daemon ping --socket s",
            "daemon ping --auto-spawn",
            "daemon serve --idle-timeout-ms 5000",
            "ps",
            "ps list",
            "ps logs worker-1 --lines 20 --grep err",
            "ps stop worker-1",
            "gc --strip-replays --checkpoint-wal",
            "mv old_ws new_ws --virtual",
            "build --profile p.toml --output out --release --operational",
            "build compute-tcb-digest --crate-dir .",
            "completions bash",
            "__complete -- run --mo",
            "usage --provider anthropic",
            "worktree list",
            "wt add feat/demo",
            "commit -m feat(cli):demo --dry-run",
            "jobs",
            "schedule list",
            "secrets list",
            "secrets scan --env",
            "stats --html out.html",
            "toks README.md",
            "ttsr list",
            "import --from claude sess.jsonl",
            "export-html --session-id 1 --out out.html",
            "anonymize in.jsonl --out out.jsonl",
            "archive stats",
            "service generate --platform linux",
            "update --check",
            "skills list",
            "a2a discover --url https://example.com",
            "a2a bridge --bind 127.0.0.1:8090",
            "profile list",
            "profile alias oms-work --profile work --shell zsh",
            "--config used.toml --json run hello",
            "run hello --json --config used.toml",
        ] {
            let cli = parse(line).unwrap_or_else(|error| panic!("{line}: {error}"));
            assert!(cli.command.is_some() && cli.tui.is_none(), "{line}");
        }
        let alias_cli = parse("--profile work --alias oms-work --alias-shell fish")
            .expect("profile alias flags should parse cleanly");
        assert_eq!(alias_cli.profile.as_deref(), Some("work"));
        assert_eq!(alias_cli.alias.as_deref(), Some("oms-work"));
        assert_eq!(alias_cli.alias_shell.as_deref(), Some("fish"));
        assert!(alias_cli.command.is_none());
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
