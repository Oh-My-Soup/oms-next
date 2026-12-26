//! `oms-next` CLI entrypoint — lean-by-default, formally verified, pick-your-own-modules
//! OMS v2 Rust coding agent.

#![forbid(unsafe_code)]
#![expect(clippy::print_stderr, reason = "command line output")]

mod cli;
mod dispatch_admin;
mod dispatch_ext;
mod dispatch_frontends;

use std::{
    io::{self, Write},
    num::NonZeroU64,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use clap::CommandFactory as _;
use oms_admin::{
    json_output::print_json,
    terminal_text::{clean_terminal_text, escape_json_controls},
};
use oms_contracts::{ExecutionContextScope, SessionId};
use oms_next::{
    auth::{
        run_auth_add_cmd, run_auth_list_cmd, run_auth_login_cmd, run_auth_remove_cmd,
        run_auth_status_cmd,
    },
    beads_command::{BeadsAction, run_beads_cmd},
    completions::{run_completions_cmd, run_dynamic_complete_cmd},
    config::{
        ApprovalModeChoice, ExecutionModeChoice, MemoryBackendChoice, ObserverChoice,
        OmsNextConfig, OmsResult, ToolPackPreset, resolve_workspace_policy,
    },
    doctor::run_doctor,
    init_wizard::run_init_wizard_with_path,
    memory_command::{run_memory_cmd, run_memory_forget},
    mesh_options::MeshOptions,
    model_presets::apply_preset_to_launch,
    module_selection::{
        apply_module_selection, remove_replaced_programs, run_module_disable_with_path,
        run_module_enable_with_path, run_module_list,
    },
    ops::run_single_turn,
    profiles::{
        ShellKind, infer_profile_for_session, list_profiles, profile_config_path,
        render_profile_alias_script, resolve_active_profile_name,
    },
    provider_listing::{run_bedrock_models_cmd, run_providers_cmd},
    providers::Routing,
    runtime_stack::{
        GoalLaunchBudget, RuntimeLaunchOptions, parse_duration_ms_flag, parse_usd_micros_flag,
    },
    session_resume::{SessionRequest, choose_session},
    tool_listing::run_tools_cmd,
    usage_cli::run_usage_cmd,
};
use oms_platform_user::{canonicalize, user_name};

use self::{
    cli::{
        AuthCommands, BeadsSubcommands, BedrockCommands, Cli, Commands, MemoryCommands,
        ModuleCommands, ProfileCommands, RunArgs,
    },
    dispatch_admin::{
        dispatch_build, dispatch_daemon, dispatch_gc, dispatch_mv, dispatch_ps, dispatch_session,
        dispatch_store,
    },
    dispatch_ext::{
        dispatch_a2a, dispatch_anonymize, dispatch_archive, dispatch_commit, dispatch_export_html,
        dispatch_import, dispatch_jobs, dispatch_schedule, dispatch_secrets, dispatch_service,
        dispatch_skills, dispatch_stats, dispatch_toks, dispatch_ttsr, dispatch_update,
        dispatch_worktree,
    },
    dispatch_frontends::{dispatch_acp, dispatch_bare_default, dispatch_rpc, dispatch_tui},
};

/// Longest wait for tasks and blocked calls after a command ended. Dropped tool tasks kill their
/// child processes in this time.
const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

/// Stack size for the main CLI thread and Tokio worker threads (8 MiB, matching Linux/macOS
/// defaults so Windows 1 MiB debug builds never overflow during CLI parsing or async dispatch).
const CLI_STACK_SIZE_BYTES: usize = 8 * 1024 * 1024;

pub(crate) fn default_workspace() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

use crate::dispatch_frontends::safe_data_dir_for_workspace;

/// The data directory for a command that writes a credential. Fails if tools that work in the
/// current directory could read it (`R13`/`R19`), as a session there would.
fn credential_data_dir(
    explicit: Option<PathBuf>,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
    profile: Option<&str>,
) -> OmsResult<PathBuf> {
    let workspace = default_workspace();
    let is_explicit = explicit.is_some();
    let dir = safe_data_dir_for_workspace(explicit, cfg, config_path, &workspace, profile)?;
    resolve_workspace_policy(&workspace, &dir, is_explicit)?;
    Ok(dir)
}

/// Enforce `R13`/`R19` workspace trust boundaries on `cfg`: sanitize if the user `--config`
/// resides inside `workspace`, and apply `<workspace>/.oms/config.toml` through the non-escalation
/// sanitizer.
fn apply_workspace_config_guards(
    cfg: &mut OmsNextConfig,
    config_path: Option<&Path>,
    workspace: &Path,
) -> OmsResult<()> {
    for notice in cfg.sanitize_workspace_config(config_path, workspace) {
        print_note(Some(&notice));
    }
    let report = cfg.apply_project_config(workspace)?;
    for notice in report.notices() {
        print_note(Some(&notice));
    }
    Ok(())
}

fn default_actor(explicit: Option<String>) -> String {
    if let Some(actor) = explicit.filter(|name| !name.trim().is_empty()) {
        return actor;
    }
    user_name().unwrap_or_else(|| "cli".to_owned())
}

pub(crate) fn parse_optional_memory(raw: Option<&str>) -> OmsResult<Option<MemoryBackendChoice>> {
    match raw {
        Some(value) => MemoryBackendChoice::parse(value).map(Some).ok_or_else(|| {
            format!("invalid --memory `{value}` (expected `mnemopi`, `local`, or `off`)")
        }),
        None => Ok(None),
    }
}

pub(crate) fn parse_optional_observer(raw: Option<&str>) -> OmsResult<Option<ObserverChoice>> {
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
            format!("invalid --mode `{value}` (expected `normal`, `plan`, `explore`, `goal`, or `prewalk`)")
        }),
        None => Ok(None),
    }
}

pub(crate) fn parse_optional_effort(raw: Option<&str>) -> OmsResult<Option<String>> {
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
            let canonical_ws = canonicalize(&ws).unwrap_or(ws);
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

/// The approval mode that an option asks for. Without one the config decides.
pub(crate) fn approval_mode_override(yolo: bool) -> Option<ApprovalModeChoice> {
    yolo.then_some(ApprovalModeChoice::Yolo)
}

pub(crate) fn build_goal_budget(
    max_time: Option<&str>,
    warn_cost: Option<&str>,
    max_cost: Option<&str>,
) -> OmsResult<GoalLaunchBudget> {
    let max_wall_clock_ms = max_time.map(parse_duration_ms_flag).transpose()?;
    let warn_cost_micros_usd = warn_cost.map(parse_usd_micros_flag).transpose()?;
    let max_cost_micros_usd = max_cost.map(parse_usd_micros_flag).transpose()?;
    Ok(GoalLaunchBudget {
        max_wall_clock_ms,
        warn_cost_micros_usd,
        max_cost_micros_usd,
    })
}

pub(crate) fn resolve_mode_override(
    mode: Option<&str>,
    goal: Option<&str>,
    prewalk: bool,
) -> OmsResult<Option<ExecutionModeChoice>> {
    if let Some(explicit) = parse_optional_mode(mode)? {
        return Ok(Some(explicit));
    }
    if prewalk {
        return Ok(Some(ExecutionModeChoice::Prewalk));
    }
    if goal.is_some_and(|text| !text.trim().is_empty()) {
        return Ok(Some(ExecutionModeChoice::Goal));
    }
    Ok(None)
}

pub(crate) fn session_by_id(id: Option<NonZeroU64>) -> SessionRequest {
    id.map_or(SessionRequest::New, |id| {
        SessionRequest::OpenOrCreate(SessionId::new(id.get()))
    })
}

fn build_launch_options_from_run(
    args: &RunArgs,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
    profile: Option<&str>,
) -> OmsResult<RuntimeLaunchOptions> {
    let explicit_data_dir = args.data_dir.is_some();
    let workspace = args.workspace.clone().unwrap_or_else(default_workspace);
    let mut data_dir =
        safe_data_dir_for_workspace(args.data_dir.clone(), cfg, config_path, &workspace, profile)?;
    if !explicit_data_dir && profile.is_none() {
        if let Some(sid) = args.session_id.map(NonZeroU64::get) {
            if let Some((inferred_profile, inferred_dir)) = infer_profile_for_session(sid) {
                print_note(Some(&format!(
                    "inferred runtime profile `{inferred_profile}` for session #{sid}"
                )));
                data_dir = inferred_dir;
            }
        }
    }
    let mut opts = RuntimeLaunchOptions {
        workspace,
        data_dir,
        explicit_data_dir,
        session_id: None,
        branch_id: None,
        require_existing_session: false,
        provider_override: args.provider.clone(),
        model_override: args.model.clone(),
        endpoint_override: args.endpoint.clone(),
        thinking_effort_override: parse_optional_effort(args.effort.as_deref())?,
        tools_override: args.tools.as_deref().map(ToolPackPreset::parse),
        memory_override: parse_optional_memory(args.memory.as_deref())?,
        observer_override: parse_optional_observer(args.observer.as_deref())?,
        mode_override: resolve_mode_override(
            args.mode.as_deref(),
            args.goal.as_deref(),
            args.prewalk,
        )?,
        routing: Routing::default(),
        goal_override: args.goal.clone(),
        goal_budget: build_goal_budget(
            args.max_time.as_deref(),
            args.warn_cost.as_deref(),
            args.max_cost.as_deref(),
        )?,
        explicit_store_modules: args.modules.clone(),
        auto_approve: args.auto_approve,
        approval_mode_override: approval_mode_override(args.yolo),
        oms_agent_dir: args.oms_agent_dir.clone(),
        context_home_dir: None,
        mesh: MeshOptions::default(),
    };
    if let Some(preset_name) = args.preset.as_deref() {
        apply_preset_to_launch(preset_name, cfg, &mut opts)?;
    }
    Ok(opts)
}

/// Tell the user something on stderr, so that stdout stays clean.
pub(crate) fn print_note(note: Option<&str>) {
    if let Some(note) = note {
        print_to_stderr(&format!("note: {note}"));
    }
}

fn main() -> ExitCode {
    let handle = match std::thread::Builder::new()
        .name("oms-main".to_owned())
        .stack_size(CLI_STACK_SIZE_BYTES)
        .spawn(run_main)
    {
        Ok(handle) => handle,
        Err(err) => {
            eprintln!("error: failed to spawn main thread: {err}");
            return ExitCode::FAILURE;
        }
    };
    handle.join().unwrap_or_else(|_| {
        eprintln!("error: main thread panicked");
        ExitCode::FAILURE
    })
}

fn run_main() -> ExitCode {
    let cli = Cli::from_command_line();
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(CLI_STACK_SIZE_BYTES)
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("error: failed to build Tokio runtime: {err}");
            return ExitCode::FAILURE;
        }
    };

    remove_replaced_programs();
    let json_out = cli.json;
    let result = rt.block_on(Box::pin(dispatch(cli)));
    // Dropping the runtime instead would wait without limit for a blocked call, such as a DNS
    // lookup or a read from stdin.
    rt.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);

    let Err(msg) = result else {
        return ExitCode::SUCCESS;
    };
    let report = if json_out {
        escape_json_controls(&serde_json::json!({ "error": msg }).to_string())
    } else {
        // The text can quote a file from the workspace or the answer of a server.
        format!("error: {}", clean_terminal_text(&msg))
    };
    print_to_stderr(&report);
    ExitCode::FAILURE
}

#[expect(
    clippy::let_underscore_must_use,
    reason = "the terminal may be closed, and the exit code still reports a failure"
)]
fn print_to_stderr(line: &str) {
    let _ = writeln!(io::stderr(), "{line}");
}

#[expect(clippy::print_stdout, reason = "command line output")]
fn emit_profile_alias(
    alias_name: &str,
    profile_name: Option<&str>,
    shell_override: Option<&str>,
    json_out: bool,
) -> OmsResult<()> {
    let target_profile = profile_name.ok_or_else(|| {
        "specify a target profile with `--profile <NAME>` (or `OMS_PROFILE`) when generating an alias"
            .to_owned()
    })?;
    let shell = match shell_override {
        Some(raw) => ShellKind::parse(raw)?,
        None => ShellKind::detect_default(),
    };
    let script = render_profile_alias_script(alias_name, target_profile, shell)?;
    if json_out {
        print_json(&serde_json::json!({
            "alias": alias_name,
            "profile": target_profile,
            "shell": shell.as_str(),
            "script": script,
        }))
    } else {
        print!("{script}");
        Ok(())
    }
}

#[expect(clippy::print_stdout, reason = "command line output")]
fn emit_profile_list(active_profile: Option<&str>, json_out: bool) -> OmsResult<()> {
    let profiles = list_profiles();
    if json_out {
        return print_json(&serde_json::json!({
            "active_profile": active_profile,
            "profiles": profiles,
        }));
    }
    if profiles.is_empty() {
        println!("No isolated runtime profiles created yet.");
        println!("Create one automatically with `oms-next --profile <name> init`.");
    } else {
        println!("OMS Runtime Profiles:");
        for name in &profiles {
            let mark = if active_profile == Some(name.as_str()) {
                "▸"
            } else {
                " "
            };
            println!("  {mark} {name}");
        }
    }
    Ok(())
}

async fn dispatch(cli: Cli) -> OmsResult<()> {
    let json_out = cli.json;
    let subcmd_profile = match &cli.command {
        Some(Commands::Run(args)) => args.profile.as_deref(),
        _ => None,
    };
    let active_profile = resolve_active_profile_name(subcmd_profile.or(cli.profile.as_deref()))?;
    if let Some(alias_name) = cli.alias.as_deref() {
        return emit_profile_alias(
            alias_name,
            active_profile.as_deref(),
            cli.alias_shell.as_deref(),
            json_out,
        );
    }

    let config_override = match (&cli.config, &active_profile) {
        (Some(path), _) => Some(path.clone()),
        (None, Some(profile)) => Some(profile_config_path(profile)?),
        (None, None) => None,
    };
    let mut cfg = match &config_override {
        Some(path) => OmsNextConfig::load_from_path(path)?,
        None => OmsNextConfig::load_default()?,
    };
    let host_data_dir = |explicit: Option<PathBuf>| {
        safe_data_dir_for_workspace(
            explicit,
            &cfg,
            config_override.as_deref(),
            &default_workspace(),
            active_profile.as_deref(),
        )
    };

    let runs_a_session = matches!(
        cli.command,
        None | Some(Commands::Tui(_) | Commands::Run(_) | Commands::Acp(_) | Commands::Rpc(_))
    );
    if let Some(path) = cli.config.as_ref().filter(|path| !path.exists()) {
        // Otherwise a mistyped path would silently turn off the tool rules in the config.
        if runs_a_session {
            print_to_stderr(&format!(
                "note: the config `{}` does not exist, so the defaults apply",
                clean_terminal_text(&path.display().to_string())
            ));
        }
    }

    match cli.command {
        None => match cli.tui {
            Some(args) => {
                Box::pin(dispatch_tui(
                    cfg,
                    config_override,
                    args,
                    active_profile.as_deref(),
                ))
                .await
            }
            None => {
                Box::pin(dispatch_bare_default(
                    cfg,
                    config_override,
                    active_profile.as_deref(),
                    json_out,
                ))
                .await
            }
        },
        Some(Commands::Tui(args)) => {
            Box::pin(dispatch_tui(
                cfg,
                config_override,
                *args,
                active_profile.as_deref(),
            ))
            .await
        }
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
            apply_workspace_config_guards(&mut cfg, config_override.as_deref(), &workspace)?;
            let data_dir = safe_data_dir_for_workspace(
                args.data_dir,
                &cfg,
                config_override.as_deref(),
                &workspace,
                active_profile.as_deref(),
            )?;
            run_doctor(
                &cfg,
                config_override.as_deref(),
                &data_dir,
                &workspace,
                json_out,
            )
        }
        Some(Commands::Run(args)) => {
            let workspace = args.workspace.clone().unwrap_or_else(default_workspace);
            apply_workspace_config_guards(&mut cfg, config_override.as_deref(), &workspace)?;
            let mut opts = build_launch_options_from_run(
                &args,
                &cfg,
                config_override.as_deref(),
                active_profile.as_deref(),
            )?;
            let request = if args.continue_last {
                SessionRequest::Latest
            } else {
                session_by_id(args.session_id)
            };
            print_note(choose_session(request, &mut opts)?.notice());
            print_note(opts.config_yolo_notice(&cfg));
            Box::pin(run_single_turn(&cfg, opts, &args.prompt, json_out)).await
        }
        Some(Commands::Providers) => run_providers_cmd(&cfg, json_out),
        Some(Commands::Auth { command }) => match command {
            AuthCommands::Status { data_dir } => {
                let dir = host_data_dir(data_dir)?;
                run_auth_status_cmd(&dir, json_out)
            }
            AuthCommands::List { data_dir, provider } => {
                let dir = host_data_dir(data_dir)?;
                run_auth_list_cmd(&dir, provider.as_deref(), json_out)
            }
            AuthCommands::Login {
                provider,
                data_dir,
                callback_port,
            } => {
                let dir = credential_data_dir(
                    data_dir,
                    &cfg,
                    config_override.as_deref(),
                    active_profile.as_deref(),
                )?;
                Box::pin(run_auth_login_cmd(&dir, &provider, callback_port, json_out)).await
            }
            AuthCommands::Add {
                provider,
                data_dir,
                api_key_env,
                label,
            } => {
                let dir = credential_data_dir(
                    data_dir,
                    &cfg,
                    config_override.as_deref(),
                    active_profile.as_deref(),
                )?;
                run_auth_add_cmd(
                    &dir,
                    &provider,
                    api_key_env.as_deref(),
                    label.as_deref(),
                    json_out,
                )
            }
            AuthCommands::Remove { id, data_dir } => {
                let dir = host_data_dir(data_dir)?;
                run_auth_remove_cmd(&dir, id, json_out)
            }
        },
        Some(Commands::Bedrock { command }) => match command {
            BedrockCommands::Models { region, profile } => {
                Box::pin(run_bedrock_models_cmd(
                    region.as_deref(),
                    profile.as_deref(),
                    json_out,
                ))
                .await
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
                let ws = workspace.unwrap_or_else(default_workspace);
                let dir = safe_data_dir_for_workspace(
                    data_dir,
                    &cfg,
                    config_override.as_deref(),
                    &ws,
                    active_profile.as_deref(),
                )?;
                let choice = parse_optional_memory(backend.as_deref())?.unwrap_or(cfg.memory);
                let resolved_scope =
                    resolve_memory_scope(Some(ws), &dir, explicit_data_dir, scope.as_deref())?;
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
                let ws = workspace.unwrap_or_else(default_workspace);
                let dir = safe_data_dir_for_workspace(
                    data_dir,
                    &cfg,
                    config_override.as_deref(),
                    &ws,
                    active_profile.as_deref(),
                )?;
                let choice = parse_optional_memory(backend.as_deref())?.unwrap_or(cfg.memory);
                let resolved_scope =
                    resolve_memory_scope(Some(ws), &dir, explicit_data_dir, scope.as_deref())?;
                run_memory_cmd(&dir, choice, &resolved_scope, Some(&query), limit, json_out)
            }
            MemoryCommands::Forget {
                workspace,
                data_dir,
                scope,
                yes,
            } => {
                let explicit_data_dir = data_dir.is_some();
                let ws = workspace.unwrap_or_else(default_workspace);
                let dir = safe_data_dir_for_workspace(
                    data_dir,
                    &cfg,
                    config_override.as_deref(),
                    &ws,
                    active_profile.as_deref(),
                )?;
                let resolved_scope =
                    resolve_memory_scope(Some(ws), &dir, explicit_data_dir, scope.as_deref())?;
                Box::pin(run_memory_forget(&dir, &resolved_scope, yes, json_out)).await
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
        Some(Commands::Acp(args)) => {
            Box::pin(dispatch_acp(
                cfg,
                config_override,
                args,
                active_profile.as_deref(),
            ))
            .await
        }
        Some(Commands::Rpc(args)) => {
            Box::pin(dispatch_rpc(
                cfg,
                config_override,
                args,
                active_profile.as_deref(),
            ))
            .await
        }
        Some(Commands::Store { command }) => {
            Box::pin(dispatch_store(
                command,
                &cfg,
                config_override.as_deref(),
                active_profile.as_deref(),
                json_out,
            ))
            .await
        }
        Some(Commands::Session { command }) => {
            Box::pin(dispatch_session(
                command,
                &cfg,
                config_override.as_deref(),
                active_profile.as_deref(),
                json_out,
            ))
            .await
        }
        Some(Commands::Daemon { command }) => Box::pin(dispatch_daemon(command, json_out)).await,
        Some(Commands::Ps(args)) => Box::pin(dispatch_ps(args, json_out)).await,
        Some(Commands::Gc(args)) => {
            Box::pin(dispatch_gc(
                args,
                &cfg,
                config_override.as_deref(),
                active_profile.as_deref(),
                json_out,
            ))
            .await
        }
        Some(Commands::Mv(args)) => dispatch_mv(
            args,
            &cfg,
            config_override.as_deref(),
            active_profile.as_deref(),
            json_out,
        ),
        Some(Commands::Build(args)) => dispatch_build(args, json_out),
        Some(Commands::Profile { command }) => match command {
            ProfileCommands::List => emit_profile_list(active_profile.as_deref(), json_out),
            ProfileCommands::Alias {
                alias,
                profile,
                shell,
            } => {
                let resolved =
                    resolve_active_profile_name(profile.as_deref().or(active_profile.as_deref()))?;
                emit_profile_alias(&alias, resolved.as_deref(), shell.as_deref(), json_out)
            }
        },
        Some(Commands::Completions { shell }) => {
            let kind = ShellKind::parse(&shell)?;
            let cmd = Cli::command();
            run_completions_cmd(&cmd, kind)
        }
        Some(Commands::Complete { words }) => {
            let cmd = Cli::command();
            run_dynamic_complete_cmd(&cmd, &cfg, &words)
        }
        Some(Commands::Usage { data_dir, provider }) => {
            let workspace = default_workspace();
            let dir = safe_data_dir_for_workspace(
                data_dir,
                &cfg,
                config_override.as_deref(),
                &workspace,
                active_profile.as_deref(),
            )?;
            run_usage_cmd(&dir, provider.as_deref(), json_out)
        }
        Some(Commands::Worktree(args)) => {
            Box::pin(dispatch_worktree(
                args,
                &cfg,
                config_override.as_deref(),
                active_profile.as_deref(),
                json_out,
            ))
            .await
        }
        Some(Commands::Commit(args)) => Box::pin(dispatch_commit(args, json_out)).await,
        Some(Commands::Jobs(args)) => dispatch_jobs(
            args,
            &cfg,
            config_override.as_deref(),
            active_profile.as_deref(),
            json_out,
        ),
        Some(Commands::Schedule(args)) => dispatch_schedule(
            args,
            &cfg,
            config_override.as_deref(),
            active_profile.as_deref(),
            json_out,
        ),
        Some(Commands::Secrets(args)) => dispatch_secrets(
            args,
            &cfg,
            config_override.as_deref(),
            active_profile.as_deref(),
            json_out,
        ),
        Some(Commands::Stats(args)) => dispatch_stats(
            args,
            &cfg,
            config_override.as_deref(),
            active_profile.as_deref(),
            json_out,
        ),
        Some(Commands::Toks(args)) => dispatch_toks(&args, json_out),
        Some(Commands::Ttsr(args)) => dispatch_ttsr(
            args,
            &cfg,
            config_override.as_deref(),
            active_profile.as_deref(),
            json_out,
        ),
        Some(Commands::Import(args)) => dispatch_import(&args, json_out),
        Some(Commands::ExportHtml(args)) => dispatch_export_html(
            args,
            &cfg,
            config_override.as_deref(),
            active_profile.as_deref(),
            json_out,
        ),
        Some(Commands::Anonymize(args)) => dispatch_anonymize(&args, json_out),
        Some(Commands::Archive(args)) => dispatch_archive(
            args,
            &cfg,
            config_override.as_deref(),
            active_profile.as_deref(),
            json_out,
        ),
        Some(Commands::Service(args)) => dispatch_service(args, json_out),
        Some(Commands::Update(args)) => Box::pin(dispatch_update(args, json_out)).await,
        Some(Commands::Skills(args)) => dispatch_skills(
            args,
            &cfg,
            config_override.as_deref(),
            active_profile.as_deref(),
            json_out,
        ),
        Some(Commands::A2a(args)) => Box::pin(dispatch_a2a(args)).await,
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

    #[test]
    fn cli_and_dispatch_future_stay_well_below_windows_stack_limit() {
        const {
            assert!(CLI_STACK_SIZE_BYTES >= 8 * 1024 * 1024);
        }
        assert!(
            size_of::<Commands>() < 4096,
            "Commands enum unexpectedly large: {} bytes",
            size_of::<Commands>()
        );
        let cli = Cli {
            json: false,
            config: None,
            profile: None,
            alias: None,
            alias_shell: None,
            tui: None,
            command: None,
        };
        let fut = dispatch(cli);
        let fut_size = size_of_val(&fut);
        assert!(
            fut_size < 64 * 1024,
            "dispatch future unexpectedly large: {fut_size} bytes"
        );
    }
}
