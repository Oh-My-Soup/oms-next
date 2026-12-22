//! Diagnostics dashboard (`doctor`), interactive zero-bloat setup (`init`),
//! compile-time module manager (`module list|enable|disable|apply`), and
//! `providers` / `tools` / `memory` / `beads` inspection & management commands.

#![forbid(unsafe_code)]
#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "command line output"
)]

use std::{
    collections::BTreeSet,
    io::{self, Write},
    path::{Path, PathBuf},
    process::Command,
};

use oms_confinement::probe_confinement_support;
use oms_contracts::ExecutionContextScope;
use serde::Serialize;
use serde_json::Value;

use crate::{
    config::{MemoryBackendChoice, ObserverChoice, OmsNextConfig, OmsResult, default_config_path},
    modules::{
        ModuleCatalogEntry, ModuleSlot, all_module_entries, compiled_module_features,
        detect_source_dir, normalize_feature_list, resolve_module_features,
    },
    providers::{ProviderStatus, discover_provider_statuses},
    runtime_stack::{
        MemoryInspectionReport, is_wss_url, query_memory_status_and_recall, resolve_observer_ws_url,
    },
    tools::{ToolPackInfo, all_tool_infos},
};

/// Total formally verified Verus kernels in the `Oh-My-Soup` v2 architecture.
const TOTAL_VERUS_KERNELS: usize = 8;
/// Total machine-checked Verus proofs across all 8 kernels.
pub(crate) const TOTAL_VERUS_PROOFS: usize = 1_315;

/// Built-in themes supported by `oms-frontend-tui`.
const BUILTIN_THEMES: &[&str] = &["dark", "light", "alabaster", "amethyst"];
/// Built-in composer shapes supported by `oms-frontend-tui`.
const BUILTIN_SHAPES: &[&str] = &[
    "band",
    "box",
    "claude",
    "pi",
    "borderless",
    "rule",
    "field",
    "rail",
];

/// CLI action dispatched by `oms-next beads ...`.
#[derive(Debug, Clone)]
pub enum BeadsAction {
    List,
    Ready,
    Add {
        title: String,
        priority: u8,
        actor: String,
    },
    Claim {
        id: String,
        actor: String,
    },
    Close {
        id: String,
        reason: String,
    },
    Dep {
        child: String,
        blocker: String,
    },
}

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
    landlock_abi_version: Option<u32>,
    seccomp_filter_supported: bool,
    close_range_supported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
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
}

#[derive(Debug, Serialize)]
struct MiddlewareSlotReport {
    compiled: bool,
    mode: &'static str,
}

#[derive(Debug, Serialize)]
struct FrontendsSlotReport {
    tui_compiled: bool,
    acp_compiled: bool,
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
    memory: MemorySlotReport,
    observer: ObserverSlotReport,
    middleware: MiddlewareSlotReport,
    frontends: FrontendsSlotReport,
    paths: PathsReport,
}

#[derive(Debug, Serialize)]
struct ModuleListEntryReport {
    feature: &'static str,
    short_name: &'static str,
    repo: &'static str,
    slot: ModuleSlot,
    store_module_id: Option<&'static str>,
    description: &'static str,
    compiled: bool,
    configured: bool,
}

#[derive(Debug, Serialize)]
struct ModuleListOutput {
    compiled_count: usize,
    configured_count: usize,
    total_count: usize,
    needs_rebuild: bool,
    modules: Vec<ModuleListEntryReport>,
}

#[derive(Debug, Serialize)]
struct ModuleMutationOutput {
    action: &'static str,
    changed: Vec<String>,
    enabled_modules: Vec<String>,
    config_path: PathBuf,
    applied: bool,
}

#[derive(Debug, Serialize)]
struct ProvidersCmdOutput {
    default_provider: Option<String>,
    default_model: Option<String>,
    providers: Vec<ProviderStatus>,
}

#[derive(Debug, Serialize)]
struct ToolsCmdOutput {
    tools: Vec<ToolPackInfo>,
}

fn print_json<T: Serialize>(value: &T) -> OmsResult<()> {
    let rendered = serde_json::to_string_pretty(value)
        .map_err(|error| format!("failed serializing JSON output: {error}"))?;
    println!("{rendered}");
    Ok(())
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
    std::env::var_os("HOME").map(|home| {
        PathBuf::from(home)
            .join(".oms")
            .join("agent")
            .join("models.yml")
    })
}

fn json_str_field<'a>(val: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(text) = val.get(*key).and_then(Value::as_str) {
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

fn format_provider_line(status: &ProviderStatus) -> String {
    let id = status.kind.as_str();
    let mark = match (status.compiled, status.configured) {
        (true, true) => "✓",
        (true, false) => "◆",
        (false, true) => "○",
        (false, false) => "·",
    };
    let state = match (status.compiled, status.configured) {
        (true, true) => "compiled + ready",
        (true, false) => "compiled (no credentials)",
        (false, true) => "credentials found (not compiled)",
        (false, false) => "not compiled",
    };
    format!(
        "  {mark} {id:<12} {state:<34} source={:<32} default={}",
        status.source, status.default_model
    )
}

fn format_tool_line(info: &ToolPackInfo) -> String {
    let mark = if info.compiled { "✓" } else { "○" };
    let state = match (info.compiled, info.store_module_id) {
        (true, _) => "compiled",
        (false, Some(_)) => "store-installable",
        (false, None) => "not compiled",
    };
    format!(
        "  {mark} {:<12} {:<18} store={:<18} {}",
        info.short_name,
        state,
        info.store_module_id.unwrap_or("none"),
        info.description
    )
}

fn save_config_to_target(cfg: &OmsNextConfig, config_path: Option<&Path>) -> OmsResult<PathBuf> {
    match config_path {
        Some(path) => {
            cfg.save_to_path(path)?;
            Ok(path.to_path_buf())
        }
        None => cfg.save_default(),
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

    let confinement = match probe_confinement_support() {
        Ok(caps) => ConfinementReport {
            supported: true,
            landlock_abi_version: Some(caps.landlock_abi_version),
            seccomp_filter_supported: caps.seccomp_filter_supported,
            close_range_supported: caps.close_range_supported,
            error: None,
        },
        Err(err) => ConfinementReport {
            supported: false,
            landlock_abi_version: None,
            seccomp_filter_supported: false,
            close_range_supported: false,
            error: Some(err.to_string()),
        },
    };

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
    let providers = discover_provider_statuses(oms_agent_dir);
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
    };

    let middleware = MiddlewareSlotReport {
        compiled: cfg!(feature = "middleware-core"),
        mode: cfg.mode.as_str(),
    };

    let frontends = FrontendsSlotReport {
        tui_compiled: cfg!(feature = "frontend-tui"),
        acp_compiled: cfg!(feature = "frontend-acp"),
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
        memory,
        observer,
        middleware,
        frontends,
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

    println!("\n◆ OS Confinement (Fail-Closed Landlock + seccomp-BPF):");
    if report.confinement.supported {
        println!(
            "  ✓ supported  landlock_abi=v{}  seccomp_bpf={}  close_range={}",
            report.confinement.landlock_abi_version.unwrap_or(0),
            report.confinement.seccomp_filter_supported,
            report.confinement.close_range_supported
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

    println!("\n◆ Memory, Observer, Middleware & Frontends:");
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
    println!(
        "  {} middleware : compiled={}  mode={}",
        if report.middleware.compiled {
            "✓"
        } else {
            "○"
        },
        report.middleware.compiled,
        report.middleware.mode
    );
    println!(
        "  {} frontends  : tui={}  acp={}",
        if report.frontends.tui_compiled || report.frontends.acp_compiled {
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
        None => println!("  ○ config.toml : unavailable (HOME unset)"),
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

fn validate_theme(raw: &str) -> OmsResult<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if BUILTIN_THEMES.contains(&trimmed.as_str()) {
        Ok(trimmed)
    } else {
        Err(format!(
            "unknown theme `{raw}` (expected one of: {})",
            BUILTIN_THEMES.join(", ")
        ))
    }
}

fn validate_shape(raw: &str) -> OmsResult<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if BUILTIN_SHAPES.contains(&trimmed.as_str()) {
        Ok(trimmed)
    } else {
        Err(format!(
            "unknown composer shape `{raw}` (expected one of: {})",
            BUILTIN_SHAPES.join(", ")
        ))
    }
}

fn prompt_stdin_line(prompt: &str, default_val: &str) -> OmsResult<String> {
    print!("{prompt} [{default_val}]: ");
    io::stdout()
        .flush()
        .map_err(|error| format!("failed flushing stdout: {error}"))?;
    let mut line = String::new();
    match io::stdin().read_line(&mut line) {
        Ok(0) => Ok(default_val.to_owned()),
        Ok(_) => {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                Ok(default_val.to_owned())
            } else {
                Ok(trimmed.to_owned())
            }
        }
        Err(error) => Err(format!("failed reading stdin: {error}")),
    }
}

fn prompt_stdin_yn(prompt: &str, default_yes: bool) -> OmsResult<bool> {
    let hint = if default_yes { "Y/n" } else { "y/N" };
    print!("{prompt} [{hint}]: ");
    io::stdout()
        .flush()
        .map_err(|error| format!("failed flushing stdout: {error}"))?;
    let mut line = String::new();
    match io::stdin().read_line(&mut line) {
        Ok(0) => Ok(default_yes),
        Ok(_) => {
            let trimmed = line.trim().to_ascii_lowercase();
            if trimmed.is_empty() {
                Ok(default_yes)
            } else {
                Ok(matches!(trimmed.as_str(), "y" | "yes" | "1" | "true"))
            }
        }
        Err(error) => Err(format!("failed reading stdin: {error}")),
    }
}

fn derive_tools_setting_from_modules(enabled_modules: &[String]) -> String {
    let enabled_set: BTreeSet<&str> = enabled_modules.iter().map(String::as_str).collect();
    let selected_tools: Vec<&str> = all_module_entries()
        .into_iter()
        .filter(|entry| entry.slot == ModuleSlot::Tool && enabled_set.contains(entry.feature))
        .map(|entry| entry.short_name)
        .collect();
    if selected_tools.is_empty() {
        "none".to_owned()
    } else {
        selected_tools.join(",")
    }
}

fn any_tool_module<'a>(features: impl IntoIterator<Item = &'a str>) -> bool {
    let tool_features: BTreeSet<&'static str> = all_module_entries()
        .into_iter()
        .filter(|entry| entry.slot == ModuleSlot::Tool)
        .map(|entry| entry.feature)
        .collect();
    features
        .into_iter()
        .any(|feature| tool_features.contains(feature))
}

fn parse_csv_modules(raw: &str) -> OmsResult<Vec<String>> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let token = part.trim();
        if token.is_empty()
            || token.eq_ignore_ascii_case("none")
            || token.eq_ignore_ascii_case("off")
        {
            continue;
        }
        for feat in resolve_module_features(token)? {
            out.push(feat.to_owned());
        }
    }
    Ok(normalize_feature_list(&out))
}

/// Interactive or scripted zero-bloat setup wizard (`oms-next init`).
#[expect(
    clippy::too_many_arguments,
    reason = "public signature mirrors the `init` command line flags"
)]
pub fn run_init_wizard(
    cfg: &mut OmsNextConfig,
    non_interactive: bool,
    apply: bool,
    release: bool,
    modules_arg: Option<&str>,
    provider_arg: Option<&str>,
    model_arg: Option<&str>,
    theme_arg: Option<&str>,
    shape_arg: Option<&str>,
) -> OmsResult<()> {
    run_init_wizard_with_path(
        cfg,
        None,
        non_interactive,
        apply,
        release,
        modules_arg,
        provider_arg,
        model_arg,
        theme_arg,
        shape_arg,
    )
}

/// Internal variant supporting explicit `--config <path>` targeting without touching `~/.config`.
#[expect(
    clippy::too_many_arguments,
    reason = "public signature mirrors the `init` command line flags"
)]
pub fn run_init_wizard_with_path(
    cfg: &mut OmsNextConfig,
    config_path: Option<&Path>,
    non_interactive: bool,
    apply: bool,
    release: bool,
    modules_arg: Option<&str>,
    provider_arg: Option<&str>,
    model_arg: Option<&str>,
    theme_arg: Option<&str>,
    shape_arg: Option<&str>,
) -> OmsResult<()> {
    if let Some(theme) = theme_arg {
        cfg.theme = validate_theme(theme)?;
    }
    if let Some(shape) = shape_arg {
        cfg.composer_shape = validate_shape(shape)?;
    }

    let mut chosen: Vec<String> = if let Some(csv) = modules_arg {
        parse_csv_modules(csv)?
    } else if non_interactive {
        let mut base = normalize_feature_list(&cfg.enabled_modules);
        if base.is_empty() {
            base.push("frontend-tui".to_owned());
        }
        base
    } else {
        println!("╔══════════════════════════════════════════════════════════════════╗");
        println!("║  oms-next — Zero-Bloat Module & Profile Setup                    ║");
        println!("║  Pick ONLY the modules you want compiled into your lean binary.  ║");
        println!("╚══════════════════════════════════════════════════════════════════╝\n");

        let mut picked: Vec<String> = Vec::new();
        let current_set: BTreeSet<&str> = cfg.enabled_modules.iter().map(String::as_str).collect();

        let current_providers: Vec<&str> = all_module_entries()
            .into_iter()
            .filter(|entry| {
                entry.slot == ModuleSlot::Provider && current_set.contains(entry.feature)
            })
            .map(|entry| entry.short_name)
            .collect();
        let prov_default = if current_providers.is_empty() {
            "none".to_owned()
        } else {
            current_providers.join(",")
        };
        println!("1) Providers (comma-separated, `none`, or `all-providers`):");
        println!("   openai, anthropic, google, bedrock, ollama, azure, vertex, openrouter, xai");
        let prov_answer = prompt_stdin_line("   Select providers", &prov_default)?;
        picked.extend(parse_csv_modules(&prov_answer)?);

        println!("\n2) Memory Backend:");
        println!("   Lightweight `local` SQLite memory is always built in with zero extra deps.");
        let enable_mnemopi = prompt_stdin_yn(
            "   Enable Verus-backed `mnemopi` cognitive memory (FTS5 + 5-voice RRF)?",
            current_set.contains("memory-mnemopi"),
        )?;
        if enable_mnemopi {
            picked.push("memory-mnemopi".to_owned());
        }

        println!("\n3) Trajectory Observer:");
        let enable_observer = prompt_stdin_yn(
            "   Enable `observational` redacted trajectory observer?",
            current_set.contains("observer-observational"),
        )?;
        if enable_observer {
            picked.push("observer-observational".to_owned());
        }

        println!("\n4) Middleware:");
        let enable_middleware = prompt_stdin_yn(
            "   Enable `middleware-core` (plan/explore mode gates)?",
            current_set.contains("middleware-core"),
        )?;
        if enable_middleware {
            picked.push("middleware-core".to_owned());
        }

        let current_tools: Vec<&str> = all_module_entries()
            .into_iter()
            .filter(|entry| entry.slot == ModuleSlot::Tool && current_set.contains(entry.feature))
            .map(|entry| entry.short_name)
            .collect();
        let tools_default = if current_tools.is_empty() {
            "none".to_owned()
        } else {
            current_tools.join(",")
        };
        println!("\n5) Static Tools (comma-separated, `none`, or `all-tools`):");
        println!("   files, shell, board, mcp, lsp, dap, re-disasm, ssh, browser, desktop");
        println!(
            "   (All but `mcp` can also be installed dynamically from signed stores without compiling them in.)"
        );
        let tools_answer = prompt_stdin_line("   Select static tools", &tools_default)?;
        picked.extend(parse_csv_modules(&tools_answer)?);

        println!("\n6) Frontends:");
        let enable_tui = prompt_stdin_yn(
            "   Enable 1:1 `oh-my-soup` graphical TUI (`frontend-tui`)?",
            current_set.is_empty() || current_set.contains("frontend-tui"),
        )?;
        if enable_tui {
            picked.push("frontend-tui".to_owned());
        }
        let enable_acp = prompt_stdin_yn(
            "   Enable ACP JSON-RPC 2.0 IDE server (`frontend-acp`)?",
            current_set.contains("frontend-acp"),
        )?;
        if enable_acp {
            picked.push("frontend-acp".to_owned());
        }

        if theme_arg.is_none() && enable_tui {
            println!("\n7) TUI Appearance:");
            let theme_reply =
                prompt_stdin_line("   Theme (dark, light, alabaster, amethyst)", &cfg.theme)?;
            cfg.theme = validate_theme(&theme_reply)?;
        }
        if shape_arg.is_none() && enable_tui {
            let shape_reply = prompt_stdin_line(
                "   Composer shape (band, box, claude, pi, borderless, rule, field, rail)",
                &cfg.composer_shape,
            )?;
            cfg.composer_shape = validate_shape(&shape_reply)?;
        }

        normalize_feature_list(&picked)
    };

    if let Some(prov) = provider_arg
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        cfg.default_provider = Some(prov.to_ascii_lowercase());
        if let Ok(resolved) = resolve_module_features(prov) {
            for feat in resolved {
                if !chosen.iter().any(|existing| existing == feat) {
                    chosen.push(feat.to_owned());
                }
            }
            chosen = normalize_feature_list(&chosen);
        }
    }

    if let Some(model) = model_arg.map(str::trim).filter(|value| !value.is_empty()) {
        cfg.default_model = Some(model.to_owned());
    }

    cfg.enabled_modules = chosen;
    cfg.tools = derive_tools_setting_from_modules(&cfg.enabled_modules);
    cfg.memory = if cfg
        .enabled_modules
        .iter()
        .any(|module| module == "memory-mnemopi")
    {
        MemoryBackendChoice::Mnemopi
    } else if cfg.memory == MemoryBackendChoice::Mnemopi {
        MemoryBackendChoice::Local
    } else {
        cfg.memory
    };
    cfg.observer = if cfg
        .enabled_modules
        .iter()
        .any(|module| module == "observer-observational")
    {
        ObserverChoice::Observational
    } else {
        ObserverChoice::Off
    };

    if let Some(src) = detect_source_dir(cfg) {
        cfg.source_dir = Some(src.to_string_lossy().into_owned());
    }

    let saved_path = save_config_to_target(cfg, config_path)?;
    let selected_label = if cfg.enabled_modules.is_empty() {
        "<core-only>".to_owned()
    } else {
        cfg.enabled_modules.join(", ")
    };

    println!(
        "\n✓ Saved secret-free configuration to {} (mode 0600)",
        saved_path.display()
    );
    println!("  enabled_modules : {selected_label}");
    println!("  tools           : {}", cfg.tools);
    println!("  memory          : {}", cfg.memory.as_str());
    println!("  observer        : {}", cfg.observer.as_str());
    println!("  theme / shape   : {} / {}", cfg.theme, cfg.composer_shape);
    if let Some(ref provider) = cfg.default_provider {
        println!("  default_provider: {provider}");
    }
    if let Some(ref model) = cfg.default_model {
        println!("  default_model   : {model}");
    }

    if apply {
        println!();
        apply_module_selection(cfg, release)?;
    } else {
        let release_flag = if release { " --release" } else { "" };
        println!("\nNext step — rebuild your tailored lean binary with ONLY these modules:");
        println!("  oms-next module apply{release_flag}");
    }

    Ok(())
}

/// Display all 24 opt-in modules with compiled vs configured status (`oms-next module list`).
pub fn run_module_list(cfg: &OmsNextConfig, json_out: bool) -> OmsResult<()> {
    let configured_vec = normalize_feature_list(&cfg.enabled_modules);
    let configured_set: BTreeSet<&str> = configured_vec.iter().map(String::as_str).collect();
    let catalog = all_module_entries();

    let entries: Vec<ModuleListEntryReport> = catalog
        .iter()
        .map(|entry: &ModuleCatalogEntry| ModuleListEntryReport {
            feature: entry.feature,
            short_name: entry.short_name,
            repo: entry.repo,
            slot: entry.slot,
            store_module_id: entry.store_module_id,
            description: entry.description,
            compiled: entry.compiled,
            configured: configured_set.contains(entry.feature),
        })
        .collect();

    let compiled_set: BTreeSet<&str> = entries
        .iter()
        .filter(|entry| entry.compiled)
        .map(|entry| entry.feature)
        .collect();
    let needs_rebuild = compiled_set != configured_set;

    let out = ModuleListOutput {
        compiled_count: compiled_set.len(),
        configured_count: configured_set.len(),
        total_count: entries.len(),
        needs_rebuild,
        modules: entries,
    };

    if json_out {
        return print_json(&out);
    }

    println!(
        "oms-next Modules ({}/{} compiled, {}/{} configured in profile):",
        out.compiled_count, out.total_count, out.configured_count, out.total_count
    );

    let slots = [
        (ModuleSlot::Provider, "Providers (Slot 1)"),
        (
            ModuleSlot::Tool,
            "Tools (Slot 3 — static or signed-store confined)",
        ),
        (ModuleSlot::Memory, "Memory (Slot 2)"),
        (ModuleSlot::Observer, "Observer (Slot 2)"),
        (ModuleSlot::Middleware, "Middleware (Slot 4)"),
        (ModuleSlot::Frontend, "Frontends (Slot 6)"),
    ];

    for (slot, heading) in slots {
        println!("\n◆ {heading}:");
        for module in out.modules.iter().filter(|entry| entry.slot == slot) {
            let mark = match (module.compiled, module.configured) {
                (true, true) => "✓",
                (true, false) => "−",
                (false, true) => "+",
                (false, false) => "○",
            };
            let state = match (module.compiled, module.configured) {
                (true, true) => "compiled",
                (true, false) => "compiled (pending remove)",
                (false, true) => "selected (pending apply)",
                (false, false) => "available",
            };
            let store_hint = module
                .store_module_id
                .map_or_default(|id| format!(" [store: {id}]"));
            println!(
                "  {mark} {:<24} ({:<13}) {:<26} {}{}",
                module.feature, module.short_name, state, module.description, store_hint
            );
        }
    }

    println!(
        "\nLegend: ✓ compiled & active   + selected (run `oms-next module apply`)   − pending removal   ○ not enabled"
    );
    if out.needs_rebuild {
        println!(
            "Run `oms-next module apply` to rebuild `~/.local/bin/oms-next` with your exact selection."
        );
    }
    Ok(())
}

/// Enable one or more opt-in modules in config (and optionally rebuild immediately).
pub fn run_module_enable(
    cfg: &mut OmsNextConfig,
    names: &[String],
    apply: bool,
    release: bool,
    json_out: bool,
) -> OmsResult<()> {
    run_module_enable_with_path(cfg, None, names, apply, release, json_out)
}

/// Internal variant supporting `--config <path>`.
pub fn run_module_enable_with_path(
    cfg: &mut OmsNextConfig,
    config_path: Option<&Path>,
    names: &[String],
    apply: bool,
    release: bool,
    json_out: bool,
) -> OmsResult<()> {
    if names.is_empty() {
        return Err(
            "specify at least one module to enable (e.g. `oms-next module enable anthropic files`)"
                .to_owned(),
        );
    }
    let mut resolved = Vec::new();
    for raw in names {
        for feat in resolve_module_features(raw)? {
            resolved.push(feat.to_owned());
        }
    }

    let mut updated = cfg.enabled_modules.clone();
    updated.extend(resolved.iter().cloned());
    cfg.enabled_modules = normalize_feature_list(&updated);

    if any_tool_module(resolved.iter().map(String::as_str)) {
        cfg.tools = derive_tools_setting_from_modules(&cfg.enabled_modules);
    }
    if resolved.iter().any(|feature| feature == "memory-mnemopi") {
        cfg.memory = MemoryBackendChoice::Mnemopi;
    }
    if resolved
        .iter()
        .any(|feature| feature == "observer-observational")
    {
        cfg.observer = ObserverChoice::Observational;
    }
    if cfg.source_dir.is_none() {
        if let Some(src) = detect_source_dir(cfg) {
            cfg.source_dir = Some(src.to_string_lossy().into_owned());
        }
    }

    let saved_path = save_config_to_target(cfg, config_path)?;
    if apply {
        apply_module_selection(cfg, release)?;
    }

    let out = ModuleMutationOutput {
        action: "enable",
        changed: normalize_feature_list(&resolved),
        enabled_modules: cfg.enabled_modules.clone(),
        config_path: saved_path,
        applied: apply,
    };

    if json_out {
        print_json(&out)?;
    } else {
        println!("✓ Enabled modules: {}", out.changed.join(", "));
        println!(
            "  Profile modules : {}",
            if out.enabled_modules.is_empty() {
                "<core-only>".to_owned()
            } else {
                out.enabled_modules.join(", ")
            }
        );
        println!("  Saved config    : {}", out.config_path.display());
        if !apply {
            println!("  Rebuild binary  : oms-next module apply");
        }
    }
    Ok(())
}

/// Disable one or more opt-in modules in config (and optionally rebuild immediately).
pub fn run_module_disable(
    cfg: &mut OmsNextConfig,
    names: &[String],
    apply: bool,
    release: bool,
    json_out: bool,
) -> OmsResult<()> {
    run_module_disable_with_path(cfg, None, names, apply, release, json_out)
}

/// Internal variant supporting `--config <path>`.
pub fn run_module_disable_with_path(
    cfg: &mut OmsNextConfig,
    config_path: Option<&Path>,
    names: &[String],
    apply: bool,
    release: bool,
    json_out: bool,
) -> OmsResult<()> {
    if names.is_empty() {
        return Err(
            "specify at least one module to disable (e.g. `oms-next module disable browser`)"
                .to_owned(),
        );
    }
    let mut to_remove = BTreeSet::new();
    for raw in names {
        for feat in resolve_module_features(raw)? {
            to_remove.insert(feat.to_owned());
        }
    }

    let normalized_current = normalize_feature_list(&cfg.enabled_modules);
    cfg.enabled_modules = normalized_current
        .into_iter()
        .filter(|module| !to_remove.contains(module))
        .collect();

    if any_tool_module(to_remove.iter().map(String::as_str)) {
        cfg.tools = derive_tools_setting_from_modules(&cfg.enabled_modules);
    }
    if to_remove.contains("memory-mnemopi") && cfg.memory == MemoryBackendChoice::Mnemopi {
        cfg.memory = MemoryBackendChoice::Local;
    }
    if to_remove.contains("observer-observational") && cfg.observer == ObserverChoice::Observational
    {
        cfg.observer = ObserverChoice::Off;
    }

    let saved_path = save_config_to_target(cfg, config_path)?;
    if apply {
        apply_module_selection(cfg, release)?;
    }

    let out = ModuleMutationOutput {
        action: "disable",
        changed: to_remove.into_iter().collect(),
        enabled_modules: cfg.enabled_modules.clone(),
        config_path: saved_path,
        applied: apply,
    };

    if json_out {
        print_json(&out)?;
    } else {
        println!("✓ Disabled modules: {}", out.changed.join(", "));
        println!(
            "  Profile modules : {}",
            if out.enabled_modules.is_empty() {
                "<core-only>".to_owned()
            } else {
                out.enabled_modules.join(", ")
            }
        );
        println!("  Saved config    : {}", out.config_path.display());
        if !apply {
            println!("  Rebuild binary  : oms-next module apply");
        }
    }
    Ok(())
}

fn find_cargo_binary() -> PathBuf {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("cargo");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let fallback = PathBuf::from(home).join(".cargo").join("bin").join("cargo");
        if fallback.is_file() {
            return fallback;
        }
    }
    PathBuf::from("cargo")
}

/// Rebuild & install `~/.local/bin/oms-next` with ONLY `cfg.enabled_modules`.
pub fn apply_module_selection(cfg: &OmsNextConfig, release: bool) -> OmsResult<()> {
    let source_dir = detect_source_dir(cfg).ok_or_else(|| {
        "could not locate `oms-next` Cargo source directory; set `source_dir = \"/path/to/oms-next\"` in ~/.config/oms-next/config.toml".to_owned()
    })?;
    let home = std::env::var_os("HOME").ok_or_else(|| {
        "cannot resolve install prefix: HOME environment variable is unset".to_owned()
    })?;
    let install_root = PathBuf::from(home).join(".local");

    let features = normalize_feature_list(&cfg.enabled_modules);
    let features_csv = features.join(",");
    let cargo_bin = find_cargo_binary();

    let mut args: Vec<String> = vec![
        "install".to_owned(),
        "--path".to_owned(),
        source_dir.to_string_lossy().into_owned(),
        "--no-default-features".to_owned(),
    ];
    if !features_csv.is_empty() {
        args.push("--features".to_owned());
        args.push(features_csv.clone());
    }
    args.push("--root".to_owned());
    args.push(install_root.to_string_lossy().into_owned());
    args.push("--force".to_owned());
    if !release {
        args.push("--debug".to_owned());
    }

    eprintln!(
        "==> Rebuilding tailored lean `oms-next` ({})",
        if release { "release" } else { "fast debug" }
    );
    eprintln!(
        "    modules : {}",
        if features_csv.is_empty() {
            "<core-only>".to_owned()
        } else {
            features_csv
        }
    );
    eprintln!("    command : {} {}", cargo_bin.display(), args.join(" "));

    let status = Command::new(&cargo_bin)
        .args(&args)
        .status()
        .map_err(|error| format!("failed spawning `{}`: {error}", cargo_bin.display()))?;

    if !status.success() {
        return Err(format!(
            "`cargo install` exited with status {}",
            status
                .code()
                .map_or_else(|| "signal".to_owned(), |code| code.to_string())
        ));
    }

    eprintln!(
        "✓ Installed updated binary to {}",
        install_root.join("bin").join("oms-next").display()
    );
    Ok(())
}

/// Inspect all 9 providers (compiled state + environment/catalog availability).
pub fn run_providers_cmd(cfg: &OmsNextConfig, json_out: bool) -> OmsResult<()> {
    let oms_agent_dir = cfg.oms_agent_dir.as_deref().map(Path::new);
    let providers = discover_provider_statuses(oms_agent_dir);
    let out = ProvidersCmdOutput {
        default_provider: cfg.default_provider.clone(),
        default_model: cfg.default_model.clone(),
        providers,
    };

    if json_out {
        return print_json(&out);
    }

    println!("oms-next Providers (9 opt-in repositories):");
    if let Some(ref provider) = out.default_provider {
        println!("  default_provider : {provider}");
    }
    if let Some(ref model) = out.default_model {
        println!("  default_model    : {model}");
    }
    println!();
    for provider in &out.providers {
        println!("{}", format_provider_line(provider));
    }
    println!("\nEnable any provider without bloat:");
    println!("  oms-next module enable <provider> --apply");
    Ok(())
}

/// Inspect all 10 tool modules (compiled vs dynamically store-installable).
pub fn run_tools_cmd(json_out: bool) -> OmsResult<()> {
    let tools = all_tool_infos();
    let out = ToolsCmdOutput { tools };

    if json_out {
        return print_json(&out);
    }

    println!(
        "oms-next Tools (10 opt-in repositories; all but `mcp` also loadable from signed stores):"
    );
    println!();
    for tool in &out.tools {
        println!("{}", format_tool_line(tool));
    }
    println!("\nCompile a tool in statically:");
    println!("  oms-next module enable <tool> --apply");
    println!("Or load dynamically under Landlock + seccomp-BPF confinement:");
    println!("  oms-next store install oms/tool-<name> ...");
    Ok(())
}

/// Inspect active memory backend status or run a recall query.
pub fn run_memory_cmd(
    data_dir: &Path,
    choice: MemoryBackendChoice,
    scope: &ExecutionContextScope,
    query: Option<&str>,
    limit: usize,
    json_out: bool,
) -> OmsResult<()> {
    let report: MemoryInspectionReport =
        query_memory_status_and_recall(data_dir, choice, scope, query, limit)?;

    if json_out {
        return print_json(&report);
    }

    let report_val = serde_json::to_value(&report)
        .map_err(|error| format!("failed formatting memory inspection report: {error}"))?;

    println!("oms-next Memory ({}):", report.backend);
    println!("  compiled    : {}", report.compiled);
    println!("  initialized : {}", report.initialized);
    println!("  scope       : {}", report.scope_label);
    if let Some(db_path) = json_str_field(&report_val, &["db_path"]) {
        println!("  db_path     : {db_path}");
    }
    if let Some(entry_count) = report_val.get("entry_count").and_then(Value::as_u64) {
        println!("  entry_count : {entry_count}");
    }
    if let Some(notes_count) = report_val.get("notes_count").and_then(Value::as_u64) {
        println!("  notes_count : {notes_count}");
    }
    if let Some(fts_total) = report_val.get("fts_total_count").and_then(Value::as_u64) {
        println!("  fts_total   : {fts_total}");
    }
    if let Some(hint) = json_str_field(&report_val, &["hint"]) {
        println!("\n{hint}");
    }

    if let Some(needle) = query.map(str::trim).filter(|value| !value.is_empty()) {
        println!("  query       : {needle}");
        let hits = report_val
            .get("hits")
            .or_else(|| report_val.get("results"))
            .and_then(Value::as_array);
        match hits {
            Some(arr) if !arr.is_empty() => {
                println!("  matches     : {}", arr.len());
                for (idx, item) in arr.iter().enumerate() {
                    let key = json_str_field(item, &["key", "id", "title", "label"]).unwrap_or("");
                    let body = json_str_field(item, &["content", "value", "text", "snippet"])
                        .unwrap_or("");
                    let score_suffix = item
                        .get("score")
                        .and_then(Value::as_f64)
                        .map_or_default(|score| format!(" (score={score:.3})"));
                    if !key.is_empty() && !body.is_empty() {
                        println!("    {}. [{}]{} {}", idx + 1, key, score_suffix, body);
                    } else if !body.is_empty() {
                        println!("    {}.{} {}", idx + 1, score_suffix, body);
                    } else {
                        println!("    {}. {}", idx + 1, item);
                    }
                }
            }
            _ => println!("  matches     : 0"),
        }
    }
    Ok(())
}

/// Operate directly on the Verus-verified Beads DAG store (`oms-next beads ...`).
pub fn run_beads_cmd(workspace: &Path, action: BeadsAction, json_out: bool) -> OmsResult<()> {
    #[cfg(feature = "tool-board")]
    {
        run_beads_cmd_compiled(workspace, action, json_out)
    }

    #[cfg(not(feature = "tool-board"))]
    {
        let _ = (workspace, action, json_out);
        Err(crate::modules::format_enable_hint(
            "tool-board",
            Some("oms/tool-board"),
        ))
    }
}

#[cfg(feature = "tool-board")]
fn print_beads_issues_human(heading: &str, issues: &[oms_tool_board::BeadsIssue]) {
    println!("{heading} ({}):", issues.len());
    if issues.is_empty() {
        println!("  (none)");
        return;
    }
    for issue in issues {
        let assignee = issue
            .assignee
            .as_deref()
            .filter(|name| !name.is_empty())
            .map_or_default(|name| format!(" @{name}"));
        let blockers = if issue.blocked_by.is_empty() {
            String::new()
        } else {
            let ids: Vec<&str> = issue
                .blocked_by
                .iter()
                .map(|blocker| blocker.id.as_str())
                .collect();
            format!(" [blocked by: {}]", ids.join(", "))
        };
        println!(
            "  {} [P{}] [{}] {}{}{}",
            issue.id,
            issue.priority,
            issue.status.as_str(),
            issue.title,
            assignee,
            blockers
        );
    }
}

#[cfg(feature = "tool-board")]
fn run_beads_cmd_compiled(workspace: &Path, action: BeadsAction, json_out: bool) -> OmsResult<()> {
    use oms_tool_board::{BeadsError, BeadsRepository, CreateIssueInput, UpdateIssueInput};

    match action {
        BeadsAction::List => {
            let issues = match BeadsRepository::open(workspace) {
                Ok(repo) => repo
                    .list(None, 50, 0)
                    .map_err(|error| format!("failed listing beads: {error}"))?,
                Err(BeadsError::NotInitialized(_)) => Vec::new(),
                Err(err) => return Err(format!("failed opening beads repository: {err}")),
            };
            if json_out {
                print_json(&issues)?;
            } else {
                print_beads_issues_human("Beads issues", &issues);
            }
            Ok(())
        }
        BeadsAction::Ready => {
            let issues = match BeadsRepository::open(workspace) {
                Ok(repo) => repo
                    .ready(50, 0)
                    .map_err(|error| format!("failed computing beads ready frontier: {error}"))?,
                Err(BeadsError::NotInitialized(_)) => Vec::new(),
                Err(err) => return Err(format!("failed opening beads repository: {err}")),
            };
            if json_out {
                print_json(&issues)?;
            } else {
                print_beads_issues_human("Beads ready frontier (Verus DAG verified)", &issues);
            }
            Ok(())
        }
        BeadsAction::Add {
            title,
            priority,
            actor,
        } => {
            let repo = BeadsRepository::initialize(workspace, None)
                .map_err(|error| format!("failed initializing beads repository: {error}"))?;
            let mut input = CreateIssueInput::new(title, actor);
            input.priority = Some(priority);
            let created = repo
                .create(input)
                .map_err(|error| format!("failed creating bead: {error}"))?;
            if json_out {
                print_json(&created)?;
            } else {
                println!(
                    "✓ Created bead {} [P{}] {}",
                    created.id, created.priority, created.title
                );
            }
            Ok(())
        }
        BeadsAction::Claim { id, actor } => {
            let repo = BeadsRepository::open(workspace)
                .map_err(|error| format!("failed opening beads repository: {error}"))?;
            let claimed = repo
                .update(UpdateIssueInput {
                    id,
                    claim: Some(true),
                    actor,
                    ..UpdateIssueInput::default()
                })
                .map_err(|error| format!("failed claiming bead: {error}"))?;
            if json_out {
                print_json(&claimed)?;
            } else {
                println!(
                    "✓ Claimed bead {} ({}) -> {} [{}]",
                    claimed.id,
                    claimed.assignee.as_deref().unwrap_or("unassigned"),
                    claimed.title,
                    claimed.status.as_str()
                );
            }
            Ok(())
        }
        BeadsAction::Close { id, reason } => {
            let repo = BeadsRepository::open(workspace)
                .map_err(|error| format!("failed opening beads repository: {error}"))?;
            let reason_opt = (!reason.trim().is_empty()).then_some(reason.as_str());
            let closed = repo
                .close(&[id], reason_opt)
                .map_err(|error| format!("failed closing bead: {error}"))?;
            if json_out {
                print_json(&closed)?;
            } else if let Some(issue) = closed.first() {
                println!(
                    "✓ Closed bead {} — {}{}",
                    issue.id,
                    issue.title,
                    issue
                        .close_reason
                        .as_deref()
                        .filter(|text| !text.is_empty())
                        .map_or_default(|text| format!(" ({text})"))
                );
            }
            Ok(())
        }
        BeadsAction::Dep { child, blocker } => {
            let repo = BeadsRepository::open(workspace)
                .map_err(|error| format!("failed opening beads repository: {error}"))?;
            let actor = std::env::var("USER")
                .ok()
                .filter(|user| !user.trim().is_empty())
                .unwrap_or_else(|| "cli".to_owned());
            let inserted = repo
                .dep_add(&child, &blocker, "blocks", &actor)
                .map_err(|error| {
                    format!("failed adding dependency `{child} -> {blocker}`: {error}")
                })?;
            if json_out {
                print_json(&serde_json::json!({
                    "child": child,
                    "blocker": blocker,
                    "type": "blocks",
                    "added": inserted
                }))?;
            } else if inserted {
                println!("✓ Added blocking dependency: {child} depends on {blocker}");
            } else {
                println!("◆ Dependency already present: {child} depends on {blocker}");
            }
            Ok(())
        }
    }
}

/// Discover live Amazon Bedrock inference profiles and foundation models in `region`
/// (`oms-next bedrock models [--region <r>] [--profile <p>]`).
#[cfg_attr(
    not(feature = "provider-bedrock"),
    expect(
        clippy::unused_async,
        reason = "the function awaits only when this module is compiled in"
    )
)]
pub async fn run_bedrock_models_cmd(
    region: Option<&str>,
    profile: Option<&str>,
    json_out: bool,
) -> OmsResult<()> {
    #[cfg(feature = "provider-bedrock")]
    {
        use std::sync::Arc;

        use oms_provider_bedrock::{
            AwsCredentialChain, AwsCredentialChainOptions, BedrockDiscoveryAuth,
            BedrockDiscoveryClient, resolve_aws_region,
        };

        let resolved_region = resolve_aws_region(region, profile);
        let auth = if let Ok(bearer) = std::env::var("AWS_BEARER_TOKEN_BEDROCK") {
            let trimmed = bearer.trim();
            if trimmed.is_empty() {
                let allow_proc = matches!(
                    std::env::var("OMS_AWS_ALLOW_CREDENTIAL_PROCESS")
                        .ok()
                        .as_deref()
                        .map(str::to_ascii_lowercase)
                        .as_deref(),
                    Some("1" | "true")
                );
                let chain = Arc::new(
                    AwsCredentialChain::new_default(
                        AwsCredentialChainOptions::default()
                            .with_allow_credential_process(allow_proc),
                    )
                    .map_err(|error| {
                        format!("failed initializing AWS credential chain: {error}")
                    })?,
                );
                BedrockDiscoveryAuth::SigV4 {
                    chain,
                    profile: profile.map(ToOwned::to_owned),
                }
            } else {
                BedrockDiscoveryAuth::BearerToken(trimmed.to_owned())
            }
        } else {
            let allow_proc = matches!(
                std::env::var("OMS_AWS_ALLOW_CREDENTIAL_PROCESS")
                    .ok()
                    .as_deref()
                    .map(str::to_ascii_lowercase)
                    .as_deref(),
                Some("1" | "true")
            );
            let chain = Arc::new(
                AwsCredentialChain::new_default(
                    AwsCredentialChainOptions::default().with_allow_credential_process(allow_proc),
                )
                .map_err(|error| format!("failed initializing AWS credential chain: {error}"))?,
            );
            BedrockDiscoveryAuth::SigV4 {
                chain,
                profile: profile.map(ToOwned::to_owned),
            }
        };

        let client = BedrockDiscoveryClient::new_default(auth)
            .map_err(|error| format!("failed creating Bedrock discovery client: {error}"))?;
        let discovered = client
            .discover_all_detailed(&resolved_region)
            .await
            .map_err(|error| format!("Bedrock discovery in `{resolved_region}` failed: {error}"))?;

        if json_out {
            return print_json(&serde_json::json!({
                "region": resolved_region,
                "count": discovered.models.len(),
                "incomplete": discovered.incomplete,
                "truncated": discovered.truncated,
                "next_token": discovered.next_token,
                "warnings": discovered.warnings,
                "models": discovered.models,
            }));
        }

        println!(
            "Amazon Bedrock Models & Inference Profiles in {} ({} discovered{}):",
            resolved_region,
            discovered.models.len(),
            if discovered.incomplete {
                ", INCOMPLETE"
            } else {
                ""
            }
        );
        for warning in &discovered.warnings {
            eprintln!("warning: {warning}");
        }
        if discovered.models.is_empty() {
            println!("  (none)");
            return Ok(());
        }
        for model in &discovered.models {
            let kind_tag = if model.is_inference_profile {
                "profile"
            } else {
                "model  "
            };
            let cache_tag = if model.capabilities.supports_prompt_caching {
                "cache"
            } else {
                "-"
            };
            let stream_tag = if model.response_streaming_supported {
                "stream"
            } else {
                "sync"
            };
            println!(
                "  [{kind_tag}] {:<52} {:<26} reasoning={:?} {cache_tag}/{stream_tag}",
                model.id, model.name, model.capabilities.reasoning_api
            );
        }
        Ok(())
    }

    #[cfg(not(feature = "provider-bedrock"))]
    {
        let _ = (region, profile, json_out);
        Err(crate::modules::format_enable_hint(
            "provider-bedrock",
            Some("oms/provider-bedrock"),
        ))
    }
}
