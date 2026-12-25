//! Opt-in CLI runners for `secrets`, `stats`, and `toks`.

#![forbid(unsafe_code)]
#![cfg_attr(
    any(feature = "secrets", feature = "stats"),
    expect(clippy::print_stdout, reason = "command line output")
)]

use std::path::Path;

#[cfg(any(feature = "secrets", feature = "stats"))]
use oms_admin::json_output::print_json;

use crate::config::OmsResult;
#[cfg(not(all(feature = "secrets", feature = "stats")))]
use crate::modules::format_enable_hint;

/// Action for `oms-next secrets`.
#[derive(Debug, Clone)]
pub enum SecretsAction {
    List,
    Set {
        name: String,
        from_stdin: bool,
        description: Option<String>,
    },
    Delete {
        name: String,
    },
    Rename {
        old_name: String,
        new_name: String,
    },
    Scan {
        path: Option<String>,
        include_env: bool,
        include_high_entropy: bool,
    },
    Status,
}

/// Run `oms-next secrets` backed by `oms-secrets` (strictly zero secret leakage, `R19`/`CS-54`).
#[cfg(feature = "secrets")]
pub fn run_secrets_cmd(
    workspace: &Path,
    data_dir: &Path,
    action: SecretsAction,
    json_out: bool,
) -> OmsResult<()> {
    use std::io::Read as _;

    use oms_contracts::RelativeResourcePath;
    use oms_platform_fs_safe::ConfinedRoot;
    use oms_secrets::{
        MAX_SECRET_VALUE_BYTES, SecretName, SecretValue, SecretsCommand, SecretsCommandContext,
        SecretsCommandOutput, SecretsConfig, UserSecretStore, execute_secrets_command,
    };

    use crate::config::path_inside_workspace;

    let db_path = data_dir.join("secrets.db");
    let vault_dir = data_dir.join("secrets-vault");
    if path_inside_workspace(&db_path, workspace) || path_inside_workspace(&vault_dir, workspace) {
        return Err(format!(
            "refusing to open encrypted user secrets vault inside workspace `{}` (R13/R19)",
            workspace.display()
        ));
    }

    let store = UserSecretStore::open_with_private_file_vault(&db_path, vault_dir)
        .map_err(|error| format!("failed opening secrets vault: {error}"))?;
    let confined_root = ConfinedRoot::open(workspace).ok();
    let config = SecretsConfig::default();
    let env_vec: Vec<(String, String)> = match &action {
        SecretsAction::Scan {
            include_env: true, ..
        } => std::env::vars().collect(),
        _ => Vec::new(),
    };
    let ctx = SecretsCommandContext {
        project_root: confined_root.as_ref(),
        config: &config,
        obfuscator: None,
        env_snapshot: (!env_vec.is_empty()).then_some(env_vec.as_slice()),
    };

    let (cmd, secret_input) = match action {
        SecretsAction::List => (SecretsCommand::List, None),
        SecretsAction::Set {
            name,
            from_stdin,
            description,
        } => {
            if !from_stdin {
                return Err(
                    "pass `--stdin` to supply the secret value on standard input (raw secret values are never accepted as CLI arguments)"
                        .to_owned(),
                );
            }
            let secret_name = SecretName::parse(&name)
                .map_err(|error| format!("invalid secret name `{name}`: {error}"))?;
            let mut buf = Vec::new();
            std::io::stdin()
                .take(u64::try_from(MAX_SECRET_VALUE_BYTES.saturating_add(2)).unwrap_or(u64::MAX))
                .read_to_end(&mut buf)
                .map_err(|error| format!("failed reading secret value from stdin: {error}"))?;
            while matches!(buf.last(), Some(b'\n' | b'\r')) {
                buf.pop();
            }
            let text = String::from_utf8(buf)
                .map_err(|_| "secret value on stdin must be valid UTF-8".to_owned())?;
            let value =
                SecretValue::new(text).map_err(|error| format!("invalid secret value: {error}"))?;
            (
                SecretsCommand::Set {
                    name: secret_name,
                    from_stdin,
                    description,
                },
                Some(value),
            )
        }
        SecretsAction::Delete { name } => {
            let secret_name = SecretName::parse(&name)
                .map_err(|error| format!("invalid secret name `{name}`: {error}"))?;
            (SecretsCommand::Delete { name: secret_name }, None)
        }
        SecretsAction::Rename { old_name, new_name } => {
            let old = SecretName::parse(&old_name)
                .map_err(|error| format!("invalid secret name `{old_name}`: {error}"))?;
            let new = SecretName::parse(&new_name)
                .map_err(|error| format!("invalid secret name `{new_name}`: {error}"))?;
            (
                SecretsCommand::Rename {
                    old_name: old,
                    new_name: new,
                },
                None,
            )
        }
        SecretsAction::Scan {
            path,
            include_env,
            include_high_entropy,
        } => {
            let target_path = path
                .as_deref()
                .map(|raw| {
                    RelativeResourcePath::parse(raw)
                        .map_err(|error| format!("invalid scan path `{raw}`: {error}"))
                })
                .transpose()?;
            (
                SecretsCommand::Scan {
                    target_path,
                    include_env,
                    include_high_entropy,
                },
                None,
            )
        }
        SecretsAction::Status => (SecretsCommand::Status, None),
    };

    let output = execute_secrets_command(&cmd, &store, &ctx, secret_input)
        .map_err(|error| format!("secrets command failed: {error}"))?;

    if json_out {
        return print_json(&output);
    }

    match output {
        SecretsCommandOutput::Listed { secrets } => {
            if secrets.is_empty() {
                println!("No user secrets stored.");
            } else {
                println!("Stored User Secrets ({}):", secrets.len());
                for meta in &secrets {
                    println!(
                        "  @s:{} (updated_ms={})",
                        meta.name, meta.updated_at_unix_ms
                    );
                }
            }
        }
        SecretsCommandOutput::Saved { meta } => {
            println!("Stored secret `@s:{}` in encrypted vault.", meta.name);
        }
        SecretsCommandOutput::Deleted { name, removed } => {
            if removed {
                println!("Deleted secret `@s:{name}`.");
            } else {
                println!("Secret `@s:{name}` was not found.");
            }
        }
        SecretsCommandOutput::Renamed { old_name, meta } => {
            println!("Renamed `@s:{old_name}` -> `@s:{}`.", meta.name);
        }
        SecretsCommandOutput::Scanned { report } => {
            println!(
                "Secret scan: {} file(s) scanned, {} skipped, {} finding(s){}.",
                report.files_scanned,
                report.files_skipped,
                report.findings.len(),
                if report.truncated { " (truncated)" } else { "" }
            );
            for finding in &report.findings {
                let loc = match finding.line_number {
                    Some(line) => format!("{}:{line}", finding.location),
                    None => finding.location.clone(),
                };
                println!(
                    "  [{}] {} ({}) {}",
                    finding.rule_name, loc, finding.kind, finding.masked_preview
                );
            }
        }
        SecretsCommandOutput::Status { status } => {
            println!("Secrets Vault Status:");
            println!("  Mode:                 {:?}", status.mode);
            println!("  Stored secrets:       {}", status.stored_secret_count);
            println!("  Configured rules:     {}", status.configured_rule_count);
            println!("  Vault fingerprint:    {}", status.vault_key_fingerprint);
        }
    }
    Ok(())
}

#[cfg(not(feature = "secrets"))]
pub fn run_secrets_cmd(
    _workspace: &Path,
    _data_dir: &Path,
    _action: SecretsAction,
    _json_out: bool,
) -> OmsResult<()> {
    Err(format_enable_hint("secrets", None))
}

/// Run `oms-next stats` showing durable SQLite rollups and optionally rendering a single-file HTML dashboard.
#[cfg(feature = "stats")]
pub fn run_stats_cmd(
    data_dir: &Path,
    provider: Option<&str>,
    html_out: Option<&Path>,
    json_out: bool,
) -> OmsResult<()> {
    use oms_stats::{
        DEFAULT_STATS_DB_FILENAME, DashboardRenderInput, ProviderKey, StatsFilter, StatsStore,
        TimeGranularity, format_stats_summary_text, render_dashboard_html,
        write_dashboard_html_file,
    };

    let db_path = data_dir.join(DEFAULT_STATS_DB_FILENAME);
    let store = StatsStore::open(&db_path).map_err(|error| {
        format!(
            "failed opening stats database `{}`: {error}",
            db_path.display()
        )
    })?;
    let mut filter = StatsFilter::default();
    if let Some(raw_provider) = provider.map(str::trim).filter(|val| !val.is_empty()) {
        filter.provider = Some(
            ProviderKey::new(raw_provider)
                .map_err(|error| format!("invalid provider filter `{raw_provider}`: {error}"))?,
        );
    }

    let snapshot = store
        .build_dashboard_snapshot(&filter, TimeGranularity::Daily, 20)
        .map_err(|error| format!("failed building stats snapshot: {error}"))?;

    if let Some(path) = html_out {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|dur| u64::try_from(dur.as_millis()).ok())
            .unwrap_or(0);
        let html = render_dashboard_html(&DashboardRenderInput {
            title: "OMS Usage & Trace Dashboard".to_owned(),
            snapshot: snapshot.clone(),
            traces: Vec::new(),
            generated_at_unix_ms: now_ms,
        })
        .map_err(|error| format!("failed rendering HTML dashboard: {error}"))?;
        write_dashboard_html_file(path, &html)
            .map_err(|error| format!("failed writing dashboard `{}`: {error}", path.display()))?;
        if json_out {
            return print_json(&serde_json::json!({
                "html_path": path.display().to_string(),
                "bytes": html.len(),
                "turns": snapshot.overall.turn_count,
                "total_tokens": snapshot.overall.total_tokens,
            }));
        }
        println!(
            "Wrote self-contained HTML dashboard ({} bytes) to `{}`.",
            html.len(),
            path.display()
        );
        return Ok(());
    }

    if json_out {
        return print_json(&snapshot.overall);
    }
    println!("{}", format_stats_summary_text(&snapshot));
    Ok(())
}

#[cfg(not(feature = "stats"))]
pub fn run_stats_cmd(
    _data_dir: &Path,
    _provider: Option<&str>,
    _html_out: Option<&Path>,
    _json_out: bool,
) -> OmsResult<()> {
    Err(format_enable_hint("stats", None))
}

/// Run `oms-next toks` offline BPE-class tokenizer across stdin or a file.
#[cfg(feature = "stats")]
pub fn run_toks_cmd(path: Option<&Path>, json_out: bool) -> OmsResult<()> {
    use std::fs::File;

    use oms_stats::{OfflineTokenizer, TokenSource, format_toks_table};

    let tokenizer = OfflineTokenizer::new();
    let report = match path {
        Some(file_path) => {
            let file = File::open(file_path)
                .map_err(|error| format!("failed opening `{}`: {error}", file_path.display()))?;
            tokenizer
                .analyze_reader(
                    file,
                    TokenSource::File {
                        label: file_path.display().to_string(),
                    },
                )
                .map_err(|error| format!("failed tokenizing `{}`: {error}", file_path.display()))?
        }
        None => tokenizer
            .analyze_reader(std::io::stdin().lock(), TokenSource::Stdin)
            .map_err(|error| format!("failed tokenizing stdin: {error}"))?,
    };
    if json_out {
        return print_json(&report);
    }
    println!("{}", format_toks_table(&report));
    Ok(())
}

#[cfg(not(feature = "stats"))]
pub fn run_toks_cmd(_path: Option<&Path>, _json_out: bool) -> OmsResult<()> {
    Err(format_enable_hint("stats", None))
}
