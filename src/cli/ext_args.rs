//! Opt-in extension CLI subcommand argument definitions for `worktree`/`wt`, `commit`,
//! `jobs`, `schedule`, `secrets`, `stats`, `toks`, `ttsr`, `import`, `export-html`, `anonymize`,
//! `archive`, `service`, `update`, and `skills`.

use std::path::PathBuf;

use clap::{Args, Subcommand};

#[derive(Debug, Args)]
pub(crate) struct WorktreeArgs {
    /// Workspace repository directory (defaults to current working directory).
    #[arg(long, global = true)]
    pub(crate) workspace: Option<PathBuf>,
    /// Local OMS host data directory (defaults to `~/.local/share/oms-next`).
    #[arg(long, global = true)]
    pub(crate) data_dir: Option<PathBuf>,
    #[command(subcommand)]
    pub(crate) command: WorktreeSubcommands,
}

#[derive(Debug, Subcommand)]
pub(crate) enum WorktreeSubcommands {
    /// List managed Git worktrees and snapshot sandboxes.
    List,
    /// Create a new isolated Git worktree or `CoW` snapshot for `<branch>`.
    Add {
        /// Branch name to check out or create.
        branch: String,
    },
    /// Remove a managed worktree by ID.
    Remove {
        /// Worktree identifier shown by `oms-next worktree list`.
        id: String,
        /// Also delete the local branch if it has no unmerged commits.
        #[arg(long)]
        delete_branch: bool,
        /// Force removal even if uncommitted changes are present.
        #[arg(long)]
        force: bool,
    },
    /// Sweep orphaned (or all, with `--all`) managed worktrees.
    Clear {
        /// Include live managed worktrees as well as orphaned entries.
        #[arg(long)]
        all: bool,
        /// Preview removals without mutating the filesystem.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Args)]
pub(crate) struct CommitArgs {
    /// Workspace repository directory (defaults to current working directory).
    #[arg(long)]
    pub(crate) workspace: Option<PathBuf>,
    /// Conventional commit message to lint and apply (omitting inspects status & staged diff).
    #[arg(short = 'm', long)]
    pub(crate) message: Option<String>,
    /// Stage all tracked changes before committing.
    #[arg(short = 'a', long)]
    pub(crate) all: bool,
    /// Lint the commit message and inspect changes without creating a commit.
    #[arg(long)]
    pub(crate) dry_run: bool,
}

#[derive(Debug, Args)]
pub(crate) struct JobsArgs {
    /// Local OMS host data directory (defaults to `~/.local/share/oms-next`).
    #[arg(long)]
    pub(crate) data_dir: Option<PathBuf>,
    /// Optional action (`list` or `status`).
    #[arg(default_value = "list")]
    pub(crate) action: String,
}

#[derive(Debug, Args)]
pub(crate) struct ScheduleArgs {
    /// Local OMS host data directory (defaults to `~/.local/share/oms-next`).
    #[arg(long, global = true)]
    pub(crate) data_dir: Option<PathBuf>,
    #[command(subcommand)]
    pub(crate) command: ScheduleSubcommands,
}

#[derive(Debug, Subcommand)]
pub(crate) enum ScheduleSubcommands {
    /// List all persisted scheduled prompts across sessions.
    List {
        /// Optional numeric session ID filter.
        #[arg(long)]
        session_id: Option<u64>,
    },
    /// Cancel a persisted schedule by ID.
    Cancel {
        /// Schedule identifier.
        id: String,
    },
}

#[derive(Debug, Args)]
pub(crate) struct SecretsArgs {
    /// Workspace directory for `scan` (defaults to current working directory).
    #[arg(long, global = true)]
    pub(crate) workspace: Option<PathBuf>,
    /// Local OMS host data directory (defaults to `~/.local/share/oms-next`).
    #[arg(long, global = true)]
    pub(crate) data_dir: Option<PathBuf>,
    #[command(subcommand)]
    pub(crate) command: SecretsSubcommands,
}

#[derive(Debug, Subcommand)]
pub(crate) enum SecretsSubcommands {
    /// List stored `@s:<name>` metadata (never prints secret values).
    List,
    /// Store or update `@s:<name>` by reading its value from `--stdin` (never positional args).
    Set {
        /// Secret identifier (`[A-Za-z_][A-Za-z0-9_.-]*`).
        name: String,
        /// Read the secret value from standard input.
        #[arg(long)]
        stdin: bool,
        /// Optional non-secret description.
        #[arg(long)]
        description: Option<String>,
    },
    /// Delete `@s:<name>` from the encrypted vault.
    Delete {
        /// Secret identifier.
        name: String,
    },
    /// Rename `@s:<old>` to `@s:<new>`.
    Rename {
        /// Existing secret identifier.
        old_name: String,
        /// Replacement secret identifier.
        new_name: String,
    },
    /// Scan the confined workspace (and optionally environment) for leaked credentials.
    Scan {
        /// Optional workspace-relative path to scan.
        path: Option<String>,
        /// Also scan process environment variables (reports masked previews only).
        #[arg(long)]
        env: bool,
        /// Disable high-entropy token scanning.
        #[arg(long)]
        no_entropy: bool,
    },
    /// Show non-secret vault fingerprint and rule counts.
    Status,
}

#[derive(Debug, Args)]
pub(crate) struct StatsArgs {
    /// Local OMS host data directory (defaults to `~/.local/share/oms-next`).
    #[arg(long)]
    pub(crate) data_dir: Option<PathBuf>,
    /// Optional provider filter (e.g. `anthropic`, `openai`).
    #[arg(long)]
    pub(crate) provider: Option<String>,
    /// Optional output path to write a self-contained single-file HTML/SVG dashboard.
    #[arg(long)]
    pub(crate) html: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub(crate) struct ToksArgs {
    /// Optional input file path (reads UTF-8 text from stdin when omitted).
    pub(crate) path: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub(crate) struct TtsrArgs {
    /// Workspace directory for `.oms/ttsr.toml` discovery (defaults to current working directory).
    #[arg(long, global = true)]
    pub(crate) workspace: Option<PathBuf>,
    /// Local OMS host data directory (defaults to `~/.local/share/oms-next`).
    #[arg(long, global = true)]
    pub(crate) data_dir: Option<PathBuf>,
    #[command(subcommand)]
    pub(crate) command: TtsrSubcommands,
}

#[derive(Debug, Subcommand)]
pub(crate) enum TtsrSubcommands {
    /// List loaded TTSR rule specifications.
    List,
    /// Evaluate a text snippet against all loaded TTSR rules.
    Test {
        /// Input text snippet to test against active rules.
        snippet: String,
        /// Optional tool name context (e.g. `shell`).
        #[arg(long)]
        tool: Option<String>,
    },
}

#[derive(Debug, Args)]
pub(crate) struct ImportArgs {
    /// External agent transcript source (`claude`, `codex`, or `agy`).
    #[arg(long = "from", value_name = "SOURCE")]
    pub(crate) from: String,
    /// Path to the external JSONL or JSON transcript file.
    pub(crate) path: PathBuf,
    /// Optional output file to save normalized JSON (prints summary when omitted).
    #[arg(long)]
    pub(crate) out: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub(crate) struct ExportHtmlArgs {
    /// Numeric session ID in `sessions.sqlite` to export.
    #[arg(long)]
    pub(crate) session_id: u64,
    /// Output HTML file path.
    #[arg(long)]
    pub(crate) out: PathBuf,
    /// Color scheme (`auto`, `dark`, or `light`).
    #[arg(long, default_value = "auto")]
    pub(crate) theme: String,
    /// Local OMS host data directory (defaults to `~/.local/share/oms-next`).
    #[arg(long)]
    pub(crate) data_dir: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub(crate) struct AnonymizeArgs {
    /// Input JSONL transcript file to anonymize.
    pub(crate) path: PathBuf,
    /// Output file path for the anonymized JSONL transcript.
    #[arg(long)]
    pub(crate) out: PathBuf,
    /// Optional deterministic salt string (defaults to a generated random salt).
    #[arg(long)]
    pub(crate) salt: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct ArchiveArgs {
    /// Local OMS host data directory (defaults to `~/.local/share/oms-next`).
    #[arg(long, global = true)]
    pub(crate) data_dir: Option<PathBuf>,
    #[command(subcommand)]
    pub(crate) command: ArchiveSubcommands,
}

#[derive(Debug, Subcommand)]
pub(crate) enum ArchiveSubcommands {
    /// Index a JSONL transcript file into the SQLite FTS5 archive (`transcripts.db`).
    Index {
        /// Path to the JSONL transcript file.
        path: PathBuf,
        /// Optional project label attached to indexed entries.
        #[arg(long)]
        project: Option<String>,
    },
    /// Full-text search across indexed transcripts.
    Search {
        /// Search query string.
        query: String,
        /// Maximum number of hits to return.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Show indexed session/message counts and database statistics.
    Stats,
}

#[derive(Debug, Args)]
pub(crate) struct ServiceArgs {
    #[command(subcommand)]
    pub(crate) command: ServiceSubcommands,
}

#[derive(Debug, Subcommand)]
pub(crate) enum ServiceSubcommands {
    /// Generate a platform service unit (`systemd --user`, `launchd` plist, or `WinSW` XML).
    Generate {
        /// Target platform (`linux`, `macos`, or `windows`; defaults to current OS).
        #[arg(long)]
        platform: Option<String>,
        /// Service identifier (e.g. `oms-next`).
        #[arg(long, default_value = "oms-next")]
        id: String,
        /// Optional output path to write the rendered unit file (prints to stdout when omitted).
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

#[derive(Debug, Args)]
pub(crate) struct UpdateArgs {
    /// Check GitHub Releases for a newer version without replacing the binary.
    #[arg(long)]
    pub(crate) check: bool,
    /// Override target repository (`owner/repo`).
    #[arg(long)]
    pub(crate) repo: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct SkillsArgs {
    /// Skills registry root directory (defaults to `<data_dir>/skills`).
    #[arg(long, global = true)]
    pub(crate) skills_dir: Option<PathBuf>,
    /// Local OMS host data directory (defaults to `~/.local/share/oms-next`).
    #[arg(long, global = true)]
    pub(crate) data_dir: Option<PathBuf>,
    #[command(subcommand)]
    pub(crate) command: SkillsSubcommands,
}

#[derive(Debug, Subcommand)]
pub(crate) enum SkillsSubcommands {
    /// List installed skills.
    List,
    /// Inspect a skill's frontmatter, files, and SHA-256 integrity status.
    Inspect {
        /// Installed skill name.
        name: String,
    },
    /// Enable an installed skill.
    Enable {
        /// Installed skill name.
        name: String,
    },
    /// Disable an installed skill.
    Disable {
        /// Installed skill name.
        name: String,
    },
    /// Remove an installed skill.
    Remove {
        /// Installed skill name.
        name: String,
    },
    /// Install a local skill bundle directory into the confined skills registry.
    Install {
        /// Directory containing `SKILL.md`.
        dir: PathBuf,
        /// Overwrite an existing skill with the same name.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Args)]
pub(crate) struct A2aArgs {
    /// Arguments forwarded directly to `oms-a2a` (`discover`, `verify-card`, `send`, `stream`,
    /// `get`, `list`, `cancel`, `subscribe`, `extended-card`, `push-config`, `serve`, `bridge`).
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub(crate) args: Vec<String>,
}
