//! Interactive or scripted zero-bloat setup (`oms-next init`).

#![expect(clippy::print_stdout, reason = "command line output")]

use std::{
    collections::BTreeSet,
    io::{self, Write},
    path::Path,
};

use crate::{
    config::{MemoryBackendChoice, ObserverChoice, OmsNextConfig, OmsResult, ShellSandboxChoice},
    module_selection::{
        apply_module_selection, derive_tools_setting_from_modules, save_config_to_target,
    },
    modules::{
        ModuleSlot, all_module_entries, detect_source_dir, normalize_feature_list,
        resolve_module_features,
    },
};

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
        if picked.iter().any(|feature| feature == "tool-shell")
            && cfg.missing_shell_sandbox_notice().is_some()
        {
            println!("   This system has no sandbox for shell commands.");
            let run_unconfined = prompt_stdin_yn(
                "   Run them with all your rights? (N = only those that ask for it and that you approve)",
                false,
            )?;
            if run_unconfined {
                cfg.shell_sandbox = ShellSandboxChoice::Off;
            }
        }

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
        "\n✓ Saved secret-free configuration to {} ({})",
        saved_path.display(),
        if cfg!(windows) {
            "only you can read it"
        } else {
            "mode 0600"
        }
    );
    println!("  enabled_modules : {selected_label}");
    println!("  tools           : {}", cfg.tools);
    println!("  memory          : {}", cfg.memory.as_str());
    println!("  observer        : {}", cfg.observer.as_str());
    println!("  theme / shape   : {} / {}", cfg.theme, cfg.composer_shape);
    if cfg
        .enabled_modules
        .iter()
        .any(|module| module == "tool-shell")
    {
        if let Some(notice) = cfg.missing_shell_sandbox_notice() {
            println!("  ! {notice}");
        }
    }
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
