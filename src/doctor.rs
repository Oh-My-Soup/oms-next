//! Diagnostics dashboard (`oms-next doctor`).

#![forbid(unsafe_code)]
#![expect(clippy::print_stdout, reason = "command line output")]

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use oms_admin::json_output::print_json;
use oms_confinement::{
    ConfinementBackend, Guarantee, GuaranteeStatus, Guarantees, probe_confinement_support,
};
use oms_platform_user::home_dir;
use serde::Serialize;

use crate::{
    auth::{AuthStoreSummary, inspect_auth_store},
    config::{
        CONFIG_HOME_UNKNOWN, MemoryBackendChoice, OmsNextConfig, OmsResult,
        SHELL_SANDBOX_AVAILABLE, default_config_path,
    },
    modules::{
        all_module_entries, compiled_module_features, detect_source_dir, normalize_feature_list,
    },
    provider_listing::format_provider_line,
    providers::{ProviderStatus, discover_provider_statuses_in},
    runtime_stack::{
        ObserverLossReport, is_wss_url, last_observer_losses, resolve_observer_ws_url,
    },
    tool_listing::format_tool_line,
    tools::{ToolPackInfo, all_tool_infos},
};

/// Total formally verified Verus kernels in the `Oh-My-Soup` v2 architecture.
const TOTAL_VERUS_KERNELS: usize = 9;

/// Total machine-checked Verus proofs across all 9 kernels.
const TOTAL_VERUS_PROOFS: usize = 1_522;

#[derive(Debug, Serialize)]
struct VerusKernelStatus {
    name: &'static str,
    linked: bool,
    integrated: bool,
    required_feature: Option<&'static str>,
    runtime_consumer: &'static str,
    role: &'static str,
}

#[derive(Debug, Serialize)]
struct VerusSummary {
    total_kernels: usize,
    linked_kernels: usize,
    integrated_in_runtime_path: usize,
    total_proofs: usize,
    kernels: Vec<VerusKernelStatus>,
}

#[derive(Debug, Serialize)]
struct ConfinementReport {
    supported: bool,
    /// The next three fields are about Linux. `backend` and `guarantees` say the same for every
    /// system.
    landlock_abi_version: Option<u32>,
    seccomp_filter_supported: bool,
    close_range_supported: bool,
    backend: Option<ConfinementBackend>,
    guarantees: Guarantees,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl ConfinementReport {
    fn probe() -> Self {
        let caps = match probe_confinement_support() {
            Ok(caps) => caps,
            Err(err) => {
                return Self {
                    supported: false,
                    landlock_abi_version: None,
                    seccomp_filter_supported: false,
                    close_range_supported: false,
                    backend: None,
                    guarantees: Guarantees::new(),
                    error: Some(err.to_string()),
                };
            }
        };
        let landlock_abi_version = match caps.backend {
            ConfinementBackend::Landlock { abi_version } => Some(abi_version),
            _ => None,
        };
        let on_linux = |guarantee| {
            landlock_abi_version.is_some()
                && caps.guarantees.get(&guarantee) == Some(&GuaranteeStatus::Enforced)
        };
        Self {
            supported: true,
            landlock_abi_version,
            seccomp_filter_supported: on_linux(Guarantee::KernelInterfacesReduced),
            close_range_supported: on_linux(Guarantee::CleanHandles),
            backend: Some(caps.backend),
            guarantees: caps.guarantees,
            error: None,
        }
    }

    /// The guarantees with this status, in words.
    fn guarantees_with(&self, wanted: GuaranteeStatus) -> String {
        let names: Vec<String> = self
            .guarantees
            .iter()
            .filter(|(_, status)| **status == wanted)
            .map(|(guarantee, _)| guarantee_label(*guarantee).to_owned())
            .collect();
        list_or_none(&names)
    }
}

const fn guarantee_label(guarantee: Guarantee) -> &'static str {
    match guarantee {
        Guarantee::FileAccess => "file access",
        Guarantee::NetworkDenied => "no network",
        Guarantee::SubprocessesDenied => "no other programs",
        Guarantee::OtherProcessesProtected => "other processes protected",
        Guarantee::KernelInterfacesReduced => "fewer kernel interfaces",
        Guarantee::PrivilegeGainDenied => "no new privileges",
        Guarantee::TreeCleanup => "all processes end together",
        Guarantee::DiesWithHost => "ends with oms-next",
        Guarantee::CleanEnvironment => "clean environment",
        Guarantee::CleanHandles => "no inherited files",
        Guarantee::MemoryLimit => "memory limit",
        Guarantee::CpuTimeLimit => "CPU time limit",
        Guarantee::FileSizeLimit => "file size limit",
        Guarantee::OpenFilesLimit => "open files limit",
        Guarantee::ProcessCountLimit => "process count limit",
        Guarantee::CoreDumpsDisabled => "no core dumps",
    }
}

#[derive(Debug, Serialize)]
struct ModulesSummary {
    compiled_count: usize,
    total_count: usize,
    compiled_features: Vec<String>,
    configured_features: Vec<String>,
    needs_rebuild: bool,
}

#[derive(Debug, Serialize)]
struct MemorySlotReport {
    configured: &'static str,
    active_backend: &'static str,
    mnemopi_compiled: bool,
    local_available: bool,
}

#[derive(Debug, Serialize)]
struct ObserverSlotReport {
    configured: &'static str,
    observational_compiled: bool,
    ws_url_configured: bool,
    /// `None` when no address is configured.
    ws_url_supported: Option<bool>,
    /// What the observer lost in the last session that had an address.
    last_session_losses: Option<ObserverLossReport>,
}

/// Rules of the user config that limit what tools may do.
#[derive(Debug, Serialize)]
struct ToolRulesReport {
    approval_mode: &'static str,
    allow_home: bool,
    mcp_enable_project_config: bool,
    denied_tools: Vec<String>,
    restricted_paths: Vec<String>,
    shell_sandbox: &'static str,
    /// Whether this system has a sandbox for shell commands. Without one, `shell_sandbox =
    /// "workspace"` refuses them.
    shell_sandbox_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    shell_problem: Option<String>,
}

#[derive(Debug, Serialize)]
struct MiddlewareSlotReport {
    compiled: bool,
    advanced_compiled: bool,
    mode: &'static str,
}

#[derive(Debug, Serialize)]
struct FrontendsSlotReport {
    tui_compiled: bool,
    acp_compiled: bool,
    rpc_compiled: bool,
}

#[derive(Debug, Serialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "JSON diagnostic report exposes one boolean per optional extension crate"
)]
struct ExtensionsReport {
    worktree_compiled: bool,
    secrets_compiled: bool,
    stats_compiled: bool,
    session_ops_compiled: bool,
    async_jobs_compiled: bool,
    a2a_compiled: bool,
}

#[derive(Debug, Serialize)]
struct PathsReport {
    config_path: Option<PathBuf>,
    config_exists: bool,
    models_yml_path: Option<PathBuf>,
    models_yml_exists: bool,
    data_dir: PathBuf,
    workspace: PathBuf,
    source_dir: Option<PathBuf>,
}

/// Structured diagnostics payload emitted by `oms-next doctor --json`.
#[derive(Debug, Serialize)]
struct DoctorReport {
    version: String,
    verus: VerusSummary,
    confinement: ConfinementReport,
    modules: ModulesSummary,
    providers: Vec<ProviderStatus>,
    tools: Vec<ToolPackInfo>,
    tool_rules: ToolRulesReport,
    auth: AuthStoreSummary,
    context_discovery_compiled: bool,
    memory: MemorySlotReport,
    observer: ObserverSlotReport,
    middleware: MiddlewareSlotReport,
    frontends: FrontendsSlotReport,
    extensions: ExtensionsReport,
    paths: PathsReport,
}

fn list_or_none(items: &[String]) -> String {
    if items.is_empty() {
        "none".to_owned()
    } else {
        items.join(", ")
    }
}

fn verus_kernel_statuses() -> VerusSummary {
    let kernels = vec![
        VerusKernelStatus {
            name: "oms-kernel",
            linked: true,
            integrated: true,
            required_feature: None,
            runtime_consumer: "oms-runtime",
            role: "session state machine, tool barrier, capability admission & approvals",
        },
        VerusKernelStatus {
            name: "oms-move-kernel",
            linked: true,
            integrated: true,
            required_feature: None,
            runtime_consumer: "oms-storage-sqlite",
            role: "atomic 2PC fenced cross-node session move protocol",
        },
        VerusKernelStatus {
            name: "oms-redaction-kernel",
            linked: true,
            integrated: true,
            required_feature: None,
            runtime_consumer: "oms-security-runtime",
            role: "streaming bounded-literal secret redactor",
        },
        VerusKernelStatus {
            name: "oms-store-kernel",
            linked: true,
            integrated: true,
            required_feature: None,
            runtime_consumer: "oms-store",
            role: "TUF monotonicity, archive safety & anti-shadowing guards",
        },
        VerusKernelStatus {
            name: "oms-compaction-kernel",
            linked: true,
            integrated: true,
            required_feature: None,
            runtime_consumer: "oms-runtime (compaction), oms-tool-desktop (coords)",
            role: "minimal compaction stages, safe transcript cuts & coordinate scaling",
        },
        VerusKernelStatus {
            name: "oms-beads-kernel",
            linked: cfg!(feature = "tool-board"),
            integrated: cfg!(feature = "tool-board"),
            required_feature: Some("tool-board"),
            runtime_consumer: "oms-tool-board",
            role: "Beads DAG acyclicity, atomic CAS claims, priority inheritance & paging",
        },
        VerusKernelStatus {
            name: "oms-board-kernel",
            linked: cfg!(feature = "tool-board"),
            integrated: cfg!(feature = "tool-board"),
            required_feature: Some("tool-board"),
            runtime_consumer: "oms-tool-board",
            role: "governed multi-agent blackboard watermarks, dibs & standing",
        },
        VerusKernelStatus {
            name: "oms-mnemopi-kernel",
            linked: cfg!(feature = "memory-mnemopi"),
            integrated: cfg!(feature = "memory-mnemopi"),
            required_feature: Some("memory-mnemopi"),
            runtime_consumer: "oms-memory-mnemopi",
            role: "Mnemopi 5-voice RRF fusion, belief ledger & conservative reward counters",
        },
        VerusKernelStatus {
            name: "oms-mesh-kernel",
            linked: cfg!(feature = "mesh"),
            integrated: cfg!(feature = "mesh"),
            required_feature: Some("mesh"),
            runtime_consumer: "oms-mesh",
            role: "swarm wait cycles, wake-ups, mailboxes, delegated rights & replay fences",
        },
    ];
    let linked_kernels = kernels.iter().filter(|kernel| kernel.linked).count();
    let integrated_in_runtime_path = kernels.iter().filter(|kernel| kernel.integrated).count();
    VerusSummary {
        total_kernels: TOTAL_VERUS_KERNELS,
        linked_kernels,
        integrated_in_runtime_path,
        total_proofs: TOTAL_VERUS_PROOFS,
        kernels,
    }
}

/// The verified kernels on one line, for the terminal UI.
#[cfg(feature = "frontend-tui")]
pub(crate) fn verus_line() -> String {
    let summary = verus_kernel_statuses();
    format!(
        "{} of {} Verus kernels are in this program, with {} proofs in total",
        summary.linked_kernels, summary.total_kernels, summary.total_proofs
    )
}

/// The sandbox of this system and what it enforces, for the terminal UI. The error says why there
/// is none.
#[cfg(feature = "frontend-tui")]
pub(crate) fn sandbox_lines() -> Result<[String; 3], String> {
    let report = ConfinementReport::probe();
    let backend = report.backend.ok_or_else(|| {
        report
            .error
            .clone()
            .unwrap_or_else(|| "unsupported platform".to_owned())
    })?;
    Ok([
        backend.to_string(),
        report.guarantees_with(GuaranteeStatus::Enforced),
        report.guarantees_with(GuaranteeStatus::NotAvailable),
    ])
}

fn detect_oms_models_yml(cfg: &OmsNextConfig) -> Option<PathBuf> {
    if let Some(dir) = cfg
        .oms_agent_dir
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Some(PathBuf::from(dir).join("models.yml"));
    }
    if let Ok(env_dir) = std::env::var("OMS_AGENT_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join("models.yml"));
        }
    }
    home_dir().map(|home| home.join(".oms").join("agent").join("models.yml"))
}

/// Why the `shell` tool cannot run a command here, if that is known in advance.
#[cfg_attr(
    not(feature = "tool-shell"),
    expect(
        unused_variables,
        reason = "only a compiled shell tool can have a problem"
    )
)]
fn shell_problem(cfg: &OmsNextConfig, workspace: &Path) -> Option<String> {
    #[cfg(feature = "tool-shell")]
    {
        crate::tool_config::shell_config(cfg, workspace, false)
            .check_shell()
            .err()
            .or_else(|| cfg.missing_shell_sandbox_notice().map(str::to_owned))
    }
    #[cfg(not(feature = "tool-shell"))]
    {
        None
    }
}

/// Run the structured `oms-next doctor` system & module health dashboard.
///
/// `config_path` is the file `cfg` was loaded from, or `None` for the default path.
pub fn run_doctor(
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
    data_dir: &Path,
    workspace: &Path,
    json_out: bool,
) -> OmsResult<()> {
    let verus = verus_kernel_statuses();

    let confinement = ConfinementReport::probe();

    let catalog = all_module_entries();
    let compiled_features: Vec<String> = compiled_module_features()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let configured_features = normalize_feature_list(&cfg.enabled_modules);
    let compiled_set: BTreeSet<&str> = compiled_features.iter().map(String::as_str).collect();
    let configured_set: BTreeSet<&str> = configured_features.iter().map(String::as_str).collect();
    let needs_rebuild = compiled_set != configured_set;

    let modules = ModulesSummary {
        compiled_count: compiled_features.len(),
        total_count: catalog.len(),
        compiled_features,
        configured_features,
        needs_rebuild,
    };

    let oms_agent_dir = cfg.oms_agent_dir.as_deref().map(Path::new);
    let providers = discover_provider_statuses_in(oms_agent_dir, Some(data_dir));
    let tools = all_tool_infos();

    let mnemopi_compiled = cfg!(feature = "memory-mnemopi");
    let active_memory = match cfg.memory {
        MemoryBackendChoice::Mnemopi if mnemopi_compiled => "mnemopi",
        MemoryBackendChoice::Mnemopi => "local (fallback; memory-mnemopi not compiled)",
        MemoryBackendChoice::Local => "local",
        MemoryBackendChoice::Off => "off",
    };

    let memory = MemorySlotReport {
        configured: cfg.memory.as_str(),
        active_backend: active_memory,
        mnemopi_compiled,
        local_available: true,
    };

    let observer_ws_url = resolve_observer_ws_url(cfg);
    let observer = ObserverSlotReport {
        configured: cfg.observer.as_str(),
        observational_compiled: cfg!(feature = "observer-observational"),
        ws_url_configured: observer_ws_url.is_some(),
        ws_url_supported: observer_ws_url.as_deref().map(|url| !is_wss_url(url)),
        last_session_losses: last_observer_losses(data_dir),
    };

    let tool_rules = ToolRulesReport {
        approval_mode: cfg.approval_mode.as_str(),
        allow_home: cfg.allow_home,
        mcp_enable_project_config: cfg.mcp.enable_project_config,
        denied_tools: cfg.denied_tools.clone(),
        restricted_paths: cfg.restricted_paths.clone(),
        shell_sandbox: cfg.shell_sandbox.as_str(),
        shell_sandbox_available: SHELL_SANDBOX_AVAILABLE,
        shell_problem: shell_problem(cfg, workspace),
    };

    let auth = inspect_auth_store(data_dir);
    let context_discovery_compiled = cfg!(feature = "context-discovery");

    let middleware = MiddlewareSlotReport {
        compiled: cfg!(feature = "middleware-core"),
        advanced_compiled: cfg!(feature = "middleware-advanced"),
        mode: cfg.mode.as_str(),
    };

    let frontends = FrontendsSlotReport {
        tui_compiled: cfg!(feature = "frontend-tui"),
        acp_compiled: cfg!(feature = "frontend-acp"),
        rpc_compiled: cfg!(feature = "frontend-rpc"),
    };

    let extensions = ExtensionsReport {
        worktree_compiled: cfg!(feature = "worktree"),
        secrets_compiled: cfg!(feature = "secrets"),
        stats_compiled: cfg!(feature = "stats"),
        session_ops_compiled: cfg!(feature = "session-ops"),
        async_jobs_compiled: cfg!(feature = "async-jobs"),
        a2a_compiled: cfg!(feature = "a2a"),
    };

    let config_path = config_path.map_or_else(default_config_path, |path| Some(path.to_path_buf()));
    let config_exists = config_path.as_ref().is_some_and(|path| path.is_file());
    let models_yml_path = detect_oms_models_yml(cfg);
    let models_yml_exists = models_yml_path.as_ref().is_some_and(|path| path.is_file());
    let source_dir = detect_source_dir(cfg);

    let report = DoctorReport {
        version: format!("oms-next {}", env!("CARGO_PKG_VERSION")),
        verus,
        confinement,
        modules,
        providers,
        tools,
        tool_rules,
        auth,
        context_discovery_compiled,
        memory,
        observer,
        middleware,
        frontends,
        extensions,
        paths: PathsReport {
            config_path,
            config_exists,
            models_yml_path,
            models_yml_exists,
            data_dir: data_dir.to_path_buf(),
            workspace: workspace.to_path_buf(),
            source_dir,
        },
    };

    if json_out {
        return print_json(&report);
    }

    println!("══════════════════════════════════════════════════════════════════════");
    println!("  {} — Diagnostics Dashboard", report.version);
    println!("══════════════════════════════════════════════════════════════════════");

    println!(
        "\n◆ Verus Formal Verification ({}/{} kernels linked, {}/{} integrated in runtime path; {} total proofs):",
        report.verus.linked_kernels,
        report.verus.total_kernels,
        report.verus.integrated_in_runtime_path,
        report.verus.total_kernels,
        report.verus.total_proofs
    );
    for kernel in &report.verus.kernels {
        let mark = if kernel.linked && kernel.integrated {
            "✓"
        } else if kernel.linked {
            "◆"
        } else {
            "○"
        };
        let origin = match kernel.required_feature {
            Some(feature) if !kernel.linked => format!("opt-in ({feature})"),
            Some(feature) if kernel.integrated => format!("linked+active ({feature})"),
            Some(feature) => format!("linked-only ({feature})"),
            None => "core (always active)".to_owned(),
        };
        println!(
            "  {mark} {:<22} {:<26} [{}] {}",
            kernel.name, origin, kernel.runtime_consumer, kernel.role
        );
    }

    println!("\n◆ Sandbox (a program that cannot be confined does not start):");
    if let Some(backend) = report.confinement.backend {
        println!("  ✓ {backend}");
        println!(
            "  enforced      : {}",
            report
                .confinement
                .guarantees_with(GuaranteeStatus::Enforced)
        );
        println!(
            "  not available : {}",
            report
                .confinement
                .guarantees_with(GuaranteeStatus::NotAvailable)
        );
    } else {
        println!(
            "  ✗ unavailable ({})",
            report
                .confinement
                .error
                .as_deref()
                .unwrap_or("unsupported platform")
        );
    }

    println!(
        "\n◆ Zero-Bloat Modules ({}/{} compiled into this binary):",
        report.modules.compiled_count, report.modules.total_count
    );
    let compiled_str = if report.modules.compiled_features.is_empty() {
        "<core-only>".to_owned()
    } else {
        report.modules.compiled_features.join(", ")
    };
    let configured_str = if report.modules.configured_features.is_empty() {
        "<core-only>".to_owned()
    } else {
        report.modules.configured_features.join(", ")
    };
    println!("  compiled   : {compiled_str}");
    println!("  configured : {configured_str}");
    if report.modules.needs_rebuild {
        println!(
            "  ! Profile differs from compiled binary — run `oms-next module apply` to rebuild."
        );
    }

    println!("\n◆ Providers ({} total):", report.providers.len());
    for provider in &report.providers {
        println!("{}", format_provider_line(provider));
    }

    println!(
        "\n◆ Tools ({} total; all but `mcp` can also be loaded from signed stores):",
        report.tools.len()
    );
    for tool in &report.tools {
        println!("{}", format_tool_line(tool));
    }

    println!("\n◆ Tool Rules:");
    println!("  approval_mode    : {}", report.tool_rules.approval_mode);
    println!("  shell_sandbox    : {}", report.tool_rules.shell_sandbox);
    if let Some(problem) = &report.tool_rules.shell_problem {
        println!("  ! {problem}");
    }
    println!(
        "  denied_tools     : {}",
        list_or_none(&report.tool_rules.denied_tools)
    );
    println!(
        "  restricted_paths : {}",
        list_or_none(&report.tool_rules.restricted_paths)
    );

    println!("\n◆ Memory, Auth, Context, Observer, Middleware & Frontends:");
    println!(
        "  {} auth       : compiled={}  initialized={}  credentials={}",
        if report.auth.compiled { "✓" } else { "○" },
        report.auth.compiled,
        report.auth.initialized,
        report.auth.credential_count
    );
    println!(
        "  {} context    : context_discovery_compiled={}",
        if report.context_discovery_compiled {
            "✓"
        } else {
            "○"
        },
        report.context_discovery_compiled
    );
    println!(
        "  {} memory     : configured={}  active={}  mnemopi_compiled={}",
        if report.memory.mnemopi_compiled || report.memory.configured != "mnemopi" {
            "✓"
        } else {
            "○"
        },
        report.memory.configured,
        report.memory.active_backend,
        report.memory.mnemopi_compiled
    );
    println!(
        "  {} observer   : configured={}  observational_compiled={}  ws_ingest={}",
        if report.observer.observational_compiled || report.observer.configured == "off" {
            "✓"
        } else {
            "○"
        },
        report.observer.configured,
        report.observer.observational_compiled,
        match report.observer.ws_url_supported {
            Some(true) => "configured",
            Some(false) => "off (wss:// not supported, use ws://)",
            None => "local-outbox",
        }
    );
    if let Some(losses) = &report.observer.last_session_losses {
        println!("               : session #{}: {losses}", losses.session_id);
    }
    println!(
        "  {} middleware : core={}  advanced={}  mode={}",
        if report.middleware.compiled || report.middleware.advanced_compiled {
            "✓"
        } else {
            "○"
        },
        report.middleware.compiled,
        report.middleware.advanced_compiled,
        report.middleware.mode
    );
    println!(
        "  {} extensions : worktree={}  secrets={}  stats={}  session_ops={}  async_jobs={}  a2a={}",
        if report.extensions.worktree_compiled
            || report.extensions.secrets_compiled
            || report.extensions.stats_compiled
            || report.extensions.session_ops_compiled
            || report.extensions.async_jobs_compiled
            || report.extensions.a2a_compiled
        {
            "✓"
        } else {
            "○"
        },
        report.extensions.worktree_compiled,
        report.extensions.secrets_compiled,
        report.extensions.stats_compiled,
        report.extensions.session_ops_compiled,
        report.extensions.async_jobs_compiled,
        report.extensions.a2a_compiled
    );
    println!(
        "  {} frontends  : tui={}  acp={}  rpc={}",
        if report.frontends.tui_compiled
            || report.frontends.acp_compiled
            || report.frontends.rpc_compiled
        {
            "✓"
        } else {
            "○"
        },
        if report.frontends.tui_compiled {
            "compiled"
        } else {
            "not compiled"
        },
        if report.frontends.acp_compiled {
            "compiled"
        } else {
            "not compiled"
        },
        if report.frontends.rpc_compiled {
            "compiled"
        } else {
            "not compiled"
        }
    );

    println!("\n◆ Paths & Catalog:");
    match &report.paths.config_path {
        Some(path) => println!(
            "  {} config.toml : {} ({})",
            if report.paths.config_exists {
                "✓"
            } else {
                "○"
            },
            path.display(),
            if report.paths.config_exists {
                "present"
            } else {
                "not created yet — run `oms-next init`"
            }
        ),
        None => println!("  ○ config.toml : unavailable ({CONFIG_HOME_UNKNOWN})"),
    }
    match &report.paths.models_yml_path {
        Some(path) => println!(
            "  {} models.yml  : {} ({})",
            if report.paths.models_yml_exists {
                "✓"
            } else {
                "○"
            },
            path.display(),
            if report.paths.models_yml_exists {
                "detected"
            } else {
                "not present"
            }
        ),
        None => println!("  ○ models.yml  : unavailable"),
    }
    println!("  ◆ data_dir    : {}", report.paths.data_dir.display());
    println!("  ◆ workspace   : {}", report.paths.workspace.display());
    if let Some(ref src) = report.paths.source_dir {
        println!("  ✓ source_dir  : {}", src.display());
    } else {
        println!(
            "  ○ source_dir  : not detected (set `source_dir` in config.toml for `module apply`)"
        );
    }

    Ok(())
}
