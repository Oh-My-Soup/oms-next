//! Administrative subcommand argument definitions for `store`, `session`, `daemon`, `ps`, `gc`,
//! `mv`, and `build`.

use std::path::PathBuf;

use clap::{Args, Subcommand};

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
    /// Create or update and sign a TUF repository directory (`1.root.json`, `targets`, `snapshot`, `timestamp`).
    PublishTuf {
        #[arg(long)]
        repo_dir: PathBuf,
        #[arg(long)]
        trust_root: String,
        #[arg(long)]
        key_out: PathBuf,
        #[arg(long)]
        pubkey_out: PathBuf,
        #[arg(long)]
        bootstrap_out: PathBuf,
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        binary: PathBuf,
        #[arg(long, value_name = "TRIPLE")]
        target: Option<String>,
        #[arg(long)]
        key_in: Option<PathBuf>,
        #[arg(long, default_value_t = 1)]
        threshold: u64,
        #[arg(long, default_value_t = 365 * 86_400)]
        expires_in_secs: u64,
        #[arg(long)]
        metadata_version: Option<u64>,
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
    /// Verify, extract, confined-handshake, and install a module from an HTTP(S) or offline TUF repository.
    InstallTuf {
        module_id: String,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        repo_url: String,
        #[arg(long)]
        bootstrap_root: PathBuf,
        #[arg(long)]
        trust_root: String,
        #[arg(long)]
        offline: bool,
        #[arg(long)]
        version: Option<String>,
        #[arg(long, default_value = "user")]
        context: String,
        #[arg(long)]
        allow_ungranted: bool,
    },
    /// Verify, extract, confined-handshake, and install a digest-pinned attested OCI module.
    InstallOci {
        /// Digest-pinned OCI reference (`oci://<host>/<repo>@sha256:<64-hex>`).
        oci_ref: String,
        #[arg(long)]
        attestation_file: PathBuf,
        #[arg(long)]
        trust_root_id: String,
        #[arg(long)]
        public_key_hex: String,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        project_dir: Option<PathBuf>,
        #[arg(long)]
        context: Option<String>,
        #[arg(long)]
        allow_ungranted: bool,
    },
    /// Quarantine and package a legacy marketplace plugin into a signed local store.
    ImportMarketplace {
        #[arg(long)]
        plugin_dir: PathBuf,
        #[arg(long)]
        store_dir: PathBuf,
        #[arg(long)]
        secret_key_file: PathBuf,
        #[arg(long)]
        publisher_id: Option<String>,
        #[arg(long)]
        trust_root_id: Option<String>,
        #[arg(long)]
        plugin_name: Option<String>,
    },
    /// Deactivate an installed module, remove it from `oms.lock`, and revoke context grants.
    Uninstall {
        module_id: String,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long, default_value = "user")]
        context: String,
    },
    /// Upgrade an active installed module to the newest compatible version in a verified local store.
    Upgrade {
        module_id: String,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        store_root: String,
        #[arg(long)]
        pubkey: String,
        #[arg(long)]
        trust_root: String,
        #[arg(long, default_value = "user")]
        context: String,
        #[arg(long)]
        allow_ungranted: bool,
    },
    /// Verify a signed local store index and list available module targets.
    Discover {
        #[arg(long)]
        store_root: String,
        #[arg(long)]
        pubkey: String,
        #[arg(long)]
        trust_root: String,
        /// Optional substring filter across module and publisher IDs.
        #[arg(long)]
        filter: Option<String>,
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
    /// Pack a durable session and its scoped blobs into a verified single-file archive (`0600`).
    Pack {
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        session_id: u64,
        #[arg(long)]
        out: PathBuf,
    },
    /// Verify and unpack a portable session archive into `sessions.sqlite`.
    Unpack {
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        archive: PathBuf,
        /// Optional target context scope override (`user` or `project:/path`).
        #[arg(long)]
        scope: Option<String>,
    },
    /// Inspect stored SQLite and live daemon lease status for sessions without mutating leases.
    Lease {
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Optional specific session ID(s) to inspect (defaults to all stored sessions).
        #[arg(long = "session-id")]
        session_ids: Vec<u64>,
        /// Optional live `oms-daemon` socket path for lease cross-checking.
        #[arg(long)]
        daemon_socket: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum DaemonCommands {
    /// Bind and serve the per-user OMS coordination daemon over a `0o600` Unix domain socket.
    Serve {
        /// Path to the per-user Unix domain socket (defaults to standard per-user daemon socket).
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Optional private (`0600`) SQLite WAL state database path for durable leases and mutexes.
        #[arg(long)]
        state_db: Option<PathBuf>,
        /// Optional idle auto-exit timeout in milliseconds once all clients and units drain.
        #[arg(long)]
        idle_timeout_ms: Option<u64>,
    },
    /// Ping a running OMS coordination daemon (auto-spawning when `--auto-spawn` is set).
    Ping {
        /// Path to the daemon's Unix domain socket (defaults to standard per-user daemon socket).
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Automatically spawn the coordination daemon if it is not currently listening.
        #[arg(long)]
        auto_spawn: bool,
    },
}

#[derive(Debug, Args)]
pub(crate) struct PsArgs {
    /// Path to the coordination daemon socket (defaults to standard per-user daemon socket).
    #[arg(long, global = true)]
    pub(crate) socket: Option<PathBuf>,
    #[command(subcommand)]
    pub(crate) command: Option<PsCommands>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum PsCommands {
    /// List supervised background process units hosted by `oms-daemon`.
    List,
    /// Read recent log lines from a supervised process unit.
    Logs {
        /// Unit identifier.
        unit_id: String,
        /// Maximum number of log lines to return.
        #[arg(long, default_value_t = 100)]
        lines: usize,
        /// Optional substring filter applied to log lines.
        #[arg(long)]
        grep: Option<String>,
    },
    /// Stop a supervised process unit hosted by `oms-daemon`.
    Stop {
        /// Unit identifier.
        unit_id: String,
    },
}

#[derive(Debug, Args)]
pub(crate) struct GcArgs {
    /// Local OMS host data directory.
    #[arg(long)]
    pub(crate) data_dir: Option<PathBuf>,
    /// Apply mutations (without `--apply`, runs in safe rolled-back dry-run mode).
    #[arg(long)]
    pub(crate) apply: bool,
    /// Strip provider replay attachments and unreferenced payload blobs from unleased sessions.
    #[arg(long)]
    pub(crate) strip_replays: bool,
    /// Delete unpinned, unleased sessions older than this many days.
    #[arg(long, alias = "archive-older-than-days")]
    pub(crate) delete_older_than_days: Option<u64>,
    /// Run `PRAGMA wal_checkpoint(TRUNCATE)` after committing GC mutations.
    #[arg(long)]
    pub(crate) checkpoint_wal: bool,
    /// Optional live `oms-daemon` socket path to protect active daemon-leased sessions fail-closed.
    #[arg(long)]
    pub(crate) daemon_socket: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub(crate) struct MvArgs {
    /// Source project workspace directory path.
    pub(crate) source: PathBuf,
    /// Destination project workspace directory path.
    pub(crate) destination: PathBuf,
    /// Update SQLite session and memory scopes without moving directories on disk.
    #[arg(long = "virtual")]
    pub(crate) virtual_only: bool,
    /// Local OMS host data directory.
    #[arg(long)]
    pub(crate) data_dir: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum BuildSubcommands {
    /// Audit a Rust crate source directory and compute its canonical RFC 6962 Merkle SHA-256 TCB digest.
    ComputeTcbDigest {
        /// Rust crate source directory containing `Cargo.toml` and `src/`.
        #[arg(long)]
        crate_dir: PathBuf,
    },
}

#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub(crate) struct BuildArgs {
    #[command(subcommand)]
    pub(crate) subcommand: Option<BuildSubcommands>,
    /// Audit a Rust crate source directory and compute its canonical RFC 6962 Merkle SHA-256 TCB digest.
    #[arg(long)]
    pub(crate) compute_tcb_digest: Option<PathBuf>,
    /// Path to declarative static profile specification (`oms-profile.toml`).
    #[arg(long)]
    pub(crate) profile: Option<PathBuf>,
    /// Destination directory for generated Cargo crate and `TCB_BUILD_ATTESTATION.json`.
    #[arg(long, visible_alias = "output-dir")]
    pub(crate) output: Option<PathBuf>,
    /// Optional explicit operator TCB approval manifest (`tcb-opt-in.toml`).
    #[arg(long)]
    pub(crate) tcb_opt_in: Option<PathBuf>,
    /// Assemble a full operational runtime profile binary (`OPERATIONAL_RUNTIME_MANIFEST.json`).
    #[arg(long)]
    pub(crate) operational: bool,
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
