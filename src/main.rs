//! `oms-next` CLI entrypoint — lean-by-default, formally verified, pick-your-own-modules
//! OMS v2 Rust coding agent.

#![forbid(unsafe_code)]
#![expect(clippy::print_stderr, reason = "command line output")]

mod cli;

use std::{
    io::{self, Write},
    num::NonZeroU64,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use oms_admin::terminal_text::{clean_terminal_text, escape_json_controls};
use oms_contracts::{ExecutionContextScope, SessionId};
#[cfg(feature = "frontend-tui")]
use oms_next::tui::{FirstSession, TuiLaunch};
use oms_next::{
    auth::{
        run_auth_add_cmd, run_auth_list_cmd, run_auth_login_cmd, run_auth_remove_cmd,
        run_auth_status_cmd,
    },
    beads_command::{BeadsAction, run_beads_cmd},
    config::{
        ApprovalModeChoice, ExecutionModeChoice, MemoryBackendChoice, ObserverChoice,
        OmsNextConfig, OmsResult, ToolPackPreset, default_data_dir, resolve_workspace_policy,
    },
    doctor::run_doctor,
    init_wizard::run_init_wizard_with_path,
    memory_command::{run_memory_cmd, run_memory_forget},
    mesh_options::MeshOptions,
    module_selection::{
        apply_module_selection, remove_replaced_programs, run_module_disable_with_path,
        run_module_enable_with_path, run_module_list,
    },
    ops::{
        run_build_profile, run_daemon_ping, run_daemon_serve, run_profile_show,
        run_session_export_v4, run_session_import_v3, run_session_import_v4, run_session_list,
        run_session_move, run_session_recover_move, run_single_turn, run_store_grant,
        run_store_init_dev, run_store_install, run_store_publish_dev, run_store_revoke,
        run_store_verify,
    },
    provider_listing::{run_bedrock_models_cmd, run_providers_cmd},
    providers::Routing,
    runtime_stack::RuntimeLaunchOptions,
    session_resume::{SessionRequest, choose_session},
    tool_listing::run_tools_cmd,
};
use oms_platform_user::{canonicalize, user_name};

use self::cli::{
    AcpArgs, AuthCommands, BeadsSubcommands, BedrockCommands, Cli, Commands, DaemonCommands,
    MemoryCommands, ModuleCommands, RunArgs, SessionCommands, StoreCommands, TuiArgs,
};

/// Longest wait for tasks and blocked calls after a command ended. Dropped tool tasks kill their
/// child processes in this time.
const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

fn default_workspace() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Resolve the host data directory while ignoring `cfg.data_dir` if the config file resides inside
/// `workspace` (`R13`/`R19`), without mutating `cfg` so downstream `sanitize_workspace_config`
/// calls still emit every security warning.
fn safe_data_dir_for_workspace(
    explicit: Option<PathBuf>,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
    workspace: &Path,
) -> OmsResult<PathBuf> {
    if let Some(dir) = explicit {
        return Ok(dir);
    }
    if let Some(configured) = cfg.safe_configured_data_dir(config_path, workspace) {
        return Ok(PathBuf::from(configured));
    }
    default_data_dir()
}

/// The data directory for a command that writes a credential. Fails if tools that work in the
/// current directory could read it (`R13`/`R19`), as a session there would.
fn credential_data_dir(
    explicit: Option<PathBuf>,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
) -> OmsResult<PathBuf> {
    let workspace = default_workspace();
    let is_explicit = explicit.is_some();
    let dir = safe_data_dir_for_workspace(explicit, cfg, config_path, &workspace)?;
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

fn parse_optional_memory(raw: Option<&str>) -> OmsResult<Option<MemoryBackendChoice>> {
    match raw {
        Some(value) => MemoryBackendChoice::parse(value).map(Some).ok_or_else(|| {
            format!("invalid --memory `{value}` (expected `mnemopi`, `local`, or `off`)")
        }),
        None => Ok(None),
    }
}

fn parse_optional_observer(raw: Option<&str>) -> OmsResult<Option<ObserverChoice>> {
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
            format!("invalid --mode `{value}` (expected `normal`, `plan`, or `explore`)")
        }),
        None => Ok(None),
    }
}

fn parse_optional_effort(raw: Option<&str>) -> OmsResult<Option<String>> {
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
fn approval_mode_override(yolo: bool) -> Option<ApprovalModeChoice> {
    yolo.then_some(ApprovalModeChoice::Yolo)
}

#[cfg(feature = "frontend-tui")]
fn build_launch_options_from_tui(
    args: &TuiArgs,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
) -> OmsResult<RuntimeLaunchOptions> {
    let explicit_data_dir = args.data_dir.is_some();
    let workspace = args.workspace.clone().unwrap_or_else(default_workspace);
    let data_dir =
        safe_data_dir_for_workspace(args.data_dir.clone(), cfg, config_path, &workspace)?;
    Ok(RuntimeLaunchOptions {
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
        mode_override: parse_optional_mode(args.mode.as_deref())?,
        routing: Routing::default(),
        goal_override: None,
        explicit_store_modules: args.modules.clone(),
        auto_approve: args.auto_approve,
        approval_mode_override: approval_mode_override(args.yolo),
        oms_agent_dir: args.oms_agent_dir.clone(),
        context_home_dir: None,
        mesh: MeshOptions {
            uses_network: true,
            listen: args.mesh_listen.clone(),
            control_plane: args.mesh_control_plane.clone(),
            node_name: args.mesh_node_name.clone(),
        },
    })
}

/// The session that the options of the terminal UI ask for.
#[cfg(feature = "frontend-tui")]
fn first_session(args: &TuiArgs) -> FirstSession {
    let request = match (args.continue_last, args.resume, args.session_id) {
        (_, Some(None), _) => return FirstSession::Choose,
        (_, Some(Some(id)), _) => SessionRequest::Existing(SessionId::new(id.get())),
        (true, None, _) => SessionRequest::Latest,
        (false, None, id) => session_by_id(id),
    };
    FirstSession::Open(request)
}

fn session_by_id(id: Option<NonZeroU64>) -> SessionRequest {
    id.map_or(SessionRequest::New, |id| {
        SessionRequest::OpenOrCreate(SessionId::new(id.get()))
    })
}

fn build_launch_options_from_run(
    args: &RunArgs,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
) -> OmsResult<RuntimeLaunchOptions> {
    let explicit_data_dir = args.data_dir.is_some();
    let workspace = args.workspace.clone().unwrap_or_else(default_workspace);
    let data_dir =
        safe_data_dir_for_workspace(args.data_dir.clone(), cfg, config_path, &workspace)?;
    Ok(RuntimeLaunchOptions {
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
        mode_override: parse_optional_mode(args.mode.as_deref())?,
        routing: Routing::default(),
        goal_override: None,
        explicit_store_modules: args.modules.clone(),
        auto_approve: args.auto_approve,
        approval_mode_override: approval_mode_override(args.yolo),
        oms_agent_dir: args.oms_agent_dir.clone(),
        context_home_dir: None,
        mesh: MeshOptions::default(),
    })
}

#[cfg(feature = "frontend-acp")]
fn build_launch_options_from_acp(
    args: &AcpArgs,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
) -> OmsResult<RuntimeLaunchOptions> {
    let explicit_data_dir = args.data_dir.is_some();
    let workspace = args.workspace.clone().unwrap_or_else(default_workspace);
    let data_dir =
        safe_data_dir_for_workspace(args.data_dir.clone(), cfg, config_path, &workspace)?;
    Ok(RuntimeLaunchOptions {
        workspace,
        data_dir,
        explicit_data_dir,
        session_id: None,
        branch_id: None,
        require_existing_session: false,
        provider_override: args.provider.clone(),
        model_override: args.model.clone(),
        endpoint_override: None,
        thinking_effort_override: None,
        routing: Routing::default(),
        tools_override: args.tools.as_deref().map(ToolPackPreset::parse),
        memory_override: parse_optional_memory(args.memory.as_deref())?,
        observer_override: None,
        mode_override: None,
        goal_override: None,
        explicit_store_modules: Vec::new(),
        auto_approve: args.auto_approve,
        approval_mode_override: None,
        oms_agent_dir: args.oms_agent_dir.clone(),
        context_home_dir: None,
        mesh: MeshOptions::default(),
    })
}

/// Tell the user something on stderr, so that stdout stays clean.
fn print_note(note: Option<&str>) {
    if let Some(note) = note {
        print_to_stderr(&format!("note: {note}"));
    }
}

fn main() -> ExitCode {
    let cli = Cli::from_command_line();
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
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
    let result = rt.block_on(dispatch(cli));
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

async fn dispatch(cli: Cli) -> OmsResult<()> {
    let json_out = cli.json;
    let config_override = cli.config.clone();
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
        )
    };

    let runs_a_session = matches!(
        cli.command,
        None | Some(Commands::Tui(_) | Commands::Run(_) | Commands::Acp(_))
    );
    if let Some(path) = config_override.as_ref().filter(|path| !path.exists()) {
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
            Some(args) => dispatch_tui(cfg, config_override, args).await,
            None => dispatch_bare_default(cfg, config_override, json_out).await,
        },
        Some(Commands::Tui(args)) => dispatch_tui(cfg, config_override, args).await,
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
            let mut opts = build_launch_options_from_run(&args, &cfg, config_override.as_deref())?;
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
                let dir = credential_data_dir(data_dir, &cfg, config_override.as_deref())?;
                run_auth_login_cmd(&dir, &provider, callback_port, json_out).await
            }
            AuthCommands::Add {
                provider,
                data_dir,
                api_key_env,
                label,
            } => {
                let dir = credential_data_dir(data_dir, &cfg, config_override.as_deref())?;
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
                run_bedrock_models_cmd(region.as_deref(), profile.as_deref(), json_out).await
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
                let dir =
                    safe_data_dir_for_workspace(data_dir, &cfg, config_override.as_deref(), &ws)?;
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
                let dir =
                    safe_data_dir_for_workspace(data_dir, &cfg, config_override.as_deref(), &ws)?;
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
                let dir =
                    safe_data_dir_for_workspace(data_dir, &cfg, config_override.as_deref(), &ws)?;
                let resolved_scope =
                    resolve_memory_scope(Some(ws), &dir, explicit_data_dir, scope.as_deref())?;
                run_memory_forget(&dir, &resolved_scope, yes, json_out).await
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
        Some(Commands::Acp(args)) => dispatch_acp(cfg, config_override, args).await,
        Some(Commands::Store { command }) => match command {
            StoreCommands::InitDev {
                store_dir,
                key_out,
                pubkey_out,
                trust_root,
            } => run_store_init_dev(&store_dir, &key_out, &pubkey_out, &trust_root, json_out),
            StoreCommands::PublishDev {
                store_dir,
                key_file,
                trust_root,
                manifest,
                binary,
                target,
            } => run_store_publish_dev(
                &store_dir,
                &key_file,
                &trust_root,
                &manifest,
                &binary,
                target.as_deref(),
                json_out,
            ),
            StoreCommands::Grant {
                data_dir,
                store_root,
                pubkey,
                repo_url,
                bootstrap_root,
                offline,
                trust_root,
                module,
                version,
                context,
            } => {
                let dir = host_data_dir(data_dir)?;
                run_store_grant(
                    &dir,
                    store_root.as_deref(),
                    pubkey.as_deref(),
                    repo_url.as_deref(),
                    bootstrap_root.as_deref(),
                    offline,
                    &trust_root,
                    &module,
                    version.as_deref(),
                    &context,
                    json_out,
                )
                .await
            }
            StoreCommands::Revoke {
                data_dir,
                module,
                context,
            } => {
                let dir = host_data_dir(data_dir)?;
                run_store_revoke(&dir, &module, &context, json_out)
            }
            StoreCommands::Install {
                module_id,
                data_dir,
                store_root,
                pubkey,
                trust_root,
                version,
                context,
                allow_ungranted,
            } => {
                let dir = host_data_dir(data_dir)?;
                run_store_install(
                    &module_id,
                    &dir,
                    &store_root,
                    &pubkey,
                    &trust_root,
                    version.as_deref(),
                    &context,
                    allow_ungranted,
                    json_out,
                )
                .await
            }
            StoreCommands::Verify {
                module_id,
                data_dir,
                context,
            } => {
                let dir = host_data_dir(data_dir)?;
                run_store_verify(&module_id, &dir, &context, json_out)
            }
            StoreCommands::Profile { data_dir, context } => {
                let dir = host_data_dir(data_dir)?;
                run_profile_show(&dir, &context, json_out)
            }
        },
        Some(Commands::Session { command }) => match command {
            SessionCommands::List {
                data_dir,
                limit,
                offset,
            } => {
                let dir = host_data_dir(data_dir)?;
                run_session_list(&dir, limit, offset, json_out).await
            }
            SessionCommands::ImportV3 {
                data_dir,
                jsonl,
                session_id,
            } => {
                let dir = host_data_dir(data_dir)?;
                run_session_import_v3(&dir, &jsonl, session_id, json_out)
            }
            SessionCommands::ExportV4 {
                data_dir,
                session_id,
                out,
            } => {
                let dir = host_data_dir(data_dir)?;
                run_session_export_v4(&dir, session_id, out.as_deref(), json_out)
            }
            SessionCommands::ImportV4 { data_dir, jsonl } => {
                let dir = host_data_dir(data_dir)?;
                run_session_import_v4(&dir, &jsonl, json_out)
            }
            SessionCommands::Move {
                source_db,
                dest_db,
                coordinator_db,
                session_id,
                tx_id,
                source_node_id,
                dest_node_id,
                new_writer_id,
            } => run_session_move(
                &source_db,
                &dest_db,
                &coordinator_db,
                session_id,
                tx_id,
                source_node_id,
                dest_node_id,
                new_writer_id,
                json_out,
            ),
            SessionCommands::RecoverMove {
                source_db,
                dest_db,
                coordinator_db,
                tx_id,
                fallback_writer_id,
            } => run_session_recover_move(
                &source_db,
                &dest_db,
                &coordinator_db,
                tx_id,
                fallback_writer_id,
                json_out,
            ),
        },
        Some(Commands::Daemon { command }) => match command {
            DaemonCommands::Serve { socket } => run_daemon_serve(&socket, json_out).await,
            DaemonCommands::Ping { socket } => run_daemon_ping(&socket, json_out).await,
        },
        Some(Commands::Build(args)) => run_build_profile(
            &args.profile,
            &args.output,
            args.tcb_opt_in.as_deref(),
            args.compile,
            args.release,
            args.cargo_target_dir,
            args.signing_key_file.as_deref(),
            json_out,
        ),
    }
}

#[cfg_attr(
    not(feature = "frontend-tui"),
    expect(
        clippy::print_stdout,
        clippy::unused_async,
        reason = "without the terminal UI this prints a summary and awaits nothing"
    )
)]
async fn dispatch_bare_default(
    cfg: OmsNextConfig,
    config_path: Option<PathBuf>,
    json_out: bool,
) -> OmsResult<()> {
    #[cfg(feature = "frontend-tui")]
    {
        let _ = json_out;
        dispatch_tui(cfg, config_path, TuiArgs::default()).await
    }

    #[cfg(not(feature = "frontend-tui"))]
    {
        let _ = (cfg, config_path);
        let compiled = oms_next::modules::compiled_module_features();
        if json_out {
            let payload = serde_json::json!({
                "version": format!("oms-next {}", env!("CARGO_PKG_VERSION")),
                "headless": true,
                "compiled_modules": compiled,
                "hint": "Run `oms-next init` or `oms-next module enable frontend-tui --apply` to enable the interactive TUI."
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&payload)
                    .map_err(|error| format!("failed serializing JSON output: {error}"))?
            );
        } else {
            println!(
                "oms-next {} (headless lean build — {} opt-in module(s) compiled)",
                env!("CARGO_PKG_VERSION"),
                compiled.len()
            );
            if !compiled.is_empty() {
                println!("  compiled: {}", compiled.join(", "));
            }
            println!();
            println!("Quick commands:");
            println!(
                "  oms-next init                                # Pick your modules & save config"
            );
            println!(
                "  oms-next doctor                              # Check Verus kernels, confinement & providers"
            );
            println!(
                "  oms-next module enable frontend-tui --apply  # Add the 1:1 oh-my-soup interactive TUI"
            );
            println!(
                "  oms-next run \"<prompt>\"                      # Execute a durable turn headlessly"
            );
        }
        Ok(())
    }
}

#[cfg_attr(
    not(feature = "frontend-tui"),
    expect(
        clippy::unused_async,
        reason = "the function awaits only when this module is compiled in"
    )
)]
async fn dispatch_tui(
    cfg: OmsNextConfig,
    config_path: Option<PathBuf>,
    args: TuiArgs,
) -> OmsResult<()> {
    #[cfg(feature = "frontend-tui")]
    {
        // Leave `cfg` unmutated here so `run_interactive_tui` runs `sanitize_workspace_config`
        // once and surfaces every R13/R19 warning in the TUI transcript, while
        // `build_launch_options_from_tui` still ignores untrusted workspace-resident `data_dir`.
        let launch = TuiLaunch {
            opts: build_launch_options_from_tui(&args, &cfg, config_path.as_deref())?,
            session: first_session(&args),
            offline: args.offline,
            theme: args.theme,
            shape: args.shape,
        };
        Box::pin(oms_next::tui::run_interactive_tui(cfg, config_path, launch)).await
    }

    #[cfg(not(feature = "frontend-tui"))]
    {
        let _ = (cfg, config_path, args);
        Err(oms_next::modules::format_enable_hint("frontend-tui", None))
    }
}

#[cfg_attr(
    not(feature = "frontend-acp"),
    expect(
        clippy::unused_async,
        reason = "the function awaits only when this module is compiled in"
    )
)]
async fn dispatch_acp(
    cfg: OmsNextConfig,
    config_path: Option<PathBuf>,
    args: AcpArgs,
) -> OmsResult<()> {
    #[cfg(feature = "frontend-acp")]
    {
        // Leave `cfg` unmutated here so `LiveAcpBackend::build_live_session` sanitizes against
        // each session's workspace and emits every R13/R19 warning, while
        // `build_launch_options_from_acp` still ignores untrusted workspace-resident `data_dir`.
        let opts = build_launch_options_from_acp(&args, &cfg, config_path.as_deref())?;
        oms_next::acp::run_acp_stdio_server(cfg, config_path, opts).await
    }

    #[cfg(not(feature = "frontend-acp"))]
    {
        let _ = (cfg, config_path, args);
        Err(oms_next::modules::format_enable_hint("frontend-acp", None))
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
}
