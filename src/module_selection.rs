//! Selection of the compiled modules (`oms-next module list|enable|disable|apply`).

#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "command line output"
)]

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    process::Command,
};

use oms_admin::json_output::print_json;
use serde::Serialize;

use crate::{
    config::{MemoryBackendChoice, ObserverChoice, OmsNextConfig, OmsResult},
    modules::{
        ModuleCatalogEntry, ModuleSlot, all_module_entries, detect_source_dir,
        normalize_feature_list, resolve_module_features,
    },
};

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

pub(crate) fn save_config_to_target(
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
) -> OmsResult<PathBuf> {
    match config_path {
        Some(path) => {
            cfg.save_to_path(path)?;
            Ok(path.to_path_buf())
        }
        None => cfg.save_default(),
    }
}

pub(crate) fn derive_tools_setting_from_modules(enabled_modules: &[String]) -> String {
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
