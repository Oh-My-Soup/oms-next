//! Interactive and protocol frontend dispatchers (`tui`, `acp`, `rpc`, and headless bare default).

use std::{
    num::NonZeroU64,
    path::{Path, PathBuf},
};

#[cfg(feature = "frontend-tui")]
use oms_contracts::SessionId;
#[cfg(feature = "frontend-tui")]
use oms_next::tui::{FirstSession, TuiLaunch};
#[cfg(any(
    feature = "frontend-tui",
    feature = "frontend-acp",
    feature = "frontend-rpc"
))]
use oms_next::{
    config::ToolPackPreset, mesh_options::MeshOptions, providers::Routing,
    runtime_stack::RuntimeLaunchOptions,
};
use oms_next::{
    config::{OmsNextConfig, OmsResult, default_data_dir},
    profiles::{infer_profile_for_session, profile_data_dir},
};
#[cfg(feature = "frontend-tui")]
use oms_next::{model_presets::apply_preset_to_launch, session_resume::SessionRequest};

#[cfg(feature = "frontend-tui")]
use crate::{
    approval_mode_override, parse_optional_effort, parse_optional_mode, parse_optional_observer,
    session_by_id,
};
use crate::{
    cli::{AcpArgs, RpcArgs, TuiArgs},
    print_note,
};
#[cfg(any(
    feature = "frontend-tui",
    feature = "frontend-acp",
    feature = "frontend-rpc"
))]
use crate::{default_workspace, parse_optional_memory};

/// Resolve the host data directory while ignoring `cfg.data_dir` if the config file resides inside
/// `workspace` (`R13`/`R19`), without mutating `cfg` so downstream `sanitize_workspace_config`
/// calls still emit every security warning.
pub(crate) fn safe_data_dir_for_workspace(
    explicit: Option<PathBuf>,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
    workspace: &Path,
    profile: Option<&str>,
) -> OmsResult<PathBuf> {
    if let Some(dir) = explicit {
        return Ok(dir);
    }
    if let Some(configured) = cfg.safe_configured_data_dir(config_path, workspace) {
        return Ok(PathBuf::from(configured));
    }
    if let Some(name) = profile {
        return profile_data_dir(name);
    }
    default_data_dir()
}

/// Like [`safe_data_dir_for_workspace`], for a command that opens the session `session_id`. If
/// nobody chose a directory and only one profile has that session, it is the directory of that
/// profile.
pub(crate) fn data_dir_for_session(
    explicit: Option<PathBuf>,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
    workspace: &Path,
    profile: Option<&str>,
    session_id: Option<NonZeroU64>,
) -> OmsResult<PathBuf> {
    // Session IDs start at 1 in every directory, so a profile often has another session with the
    // same ID as one in a chosen directory.
    let is_chosen = explicit.is_some()
        || profile.is_some()
        || cfg
            .safe_configured_data_dir(config_path, workspace)
            .is_some();
    let inferred = session_id
        .filter(|_| !is_chosen)
        .and_then(|id| Some((id, infer_profile_for_session(id.get())?)));
    let Some((id, (name, dir))) = inferred else {
        return safe_data_dir_for_workspace(explicit, cfg, config_path, workspace, profile);
    };

    print_note(Some(&format!(
        "inferred runtime profile `{name}` for session #{id}"
    )));
    Ok(dir)
}

#[cfg(feature = "frontend-tui")]
fn build_launch_options_from_tui(
    args: &TuiArgs,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
    profile: Option<&str>,
) -> OmsResult<RuntimeLaunchOptions> {
    let explicit_data_dir = args.data_dir.is_some();
    let workspace = args.workspace.clone().unwrap_or_else(default_workspace);
    let data_dir = data_dir_for_session(
        args.data_dir.clone(),
        cfg,
        config_path,
        &workspace,
        profile,
        args.resume.flatten().or(args.session_id),
    )?;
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
    };
    if let Some(preset_name) = args.preset.as_deref() {
        apply_preset_to_launch(preset_name, cfg, &mut opts)?;
    }
    Ok(opts)
}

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

#[cfg(feature = "frontend-acp")]
fn build_launch_options_from_acp(
    args: &AcpArgs,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
    profile: Option<&str>,
) -> OmsResult<RuntimeLaunchOptions> {
    let explicit_data_dir = args.data_dir.is_some();
    let workspace = args.workspace.clone().unwrap_or_else(default_workspace);
    let data_dir =
        safe_data_dir_for_workspace(args.data_dir.clone(), cfg, config_path, &workspace, profile)?;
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

#[cfg(feature = "frontend-rpc")]
fn build_launch_options_from_rpc(
    args: &RpcArgs,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
    profile: Option<&str>,
) -> OmsResult<RuntimeLaunchOptions> {
    let explicit_data_dir = args.data_dir.is_some();
    let workspace = args.workspace.clone().unwrap_or_else(default_workspace);
    let data_dir =
        safe_data_dir_for_workspace(args.data_dir.clone(), cfg, config_path, &workspace, profile)?;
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

/// Convert top-level `--mode rpc` [`TuiArgs`] into [`RpcArgs`].
pub(crate) fn rpc_args_from_tui(args: TuiArgs) -> RpcArgs {
    RpcArgs {
        workspace: args.workspace,
        data_dir: args.data_dir,
        provider: args.provider,
        model: args.model,
        tools: args.tools,
        memory: args.memory,
        auto_approve: args.auto_approve,
        oms_agent_dir: args.oms_agent_dir,
    }
}

#[cfg_attr(
    not(feature = "frontend-tui"),
    expect(
        clippy::print_stdout,
        reason = "without the terminal UI this prints a summary"
    )
)]
pub(crate) async fn dispatch_bare_default(
    cfg: OmsNextConfig,
    config_path: Option<PathBuf>,
    profile: Option<&str>,
    json_out: bool,
) -> OmsResult<()> {
    #[cfg(feature = "frontend-tui")]
    {
        let _ = json_out;
        dispatch_tui(cfg, config_path, TuiArgs::default(), profile).await
    }

    #[cfg(not(feature = "frontend-tui"))]
    {
        let _ = (cfg, config_path, profile);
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

pub(crate) async fn dispatch_tui(
    cfg: OmsNextConfig,
    config_path: Option<PathBuf>,
    args: TuiArgs,
    profile: Option<&str>,
) -> OmsResult<()> {
    if args
        .mode
        .as_deref()
        .is_some_and(|mode| mode.eq_ignore_ascii_case("rpc"))
    {
        return dispatch_rpc(cfg, config_path, rpc_args_from_tui(args), profile).await;
    }

    #[cfg(feature = "frontend-tui")]
    {
        let launch = TuiLaunch {
            opts: build_launch_options_from_tui(&args, &cfg, config_path.as_deref(), profile)?,
            session: first_session(&args),
            offline: args.offline,
            theme: args.theme,
            shape: args.shape,
        };
        Box::pin(oms_next::tui::run_interactive_tui(cfg, config_path, launch)).await
    }

    #[cfg(not(feature = "frontend-tui"))]
    {
        let _ = (cfg, config_path, args, profile);
        Err(oms_next::modules::format_enable_hint("frontend-tui", None))
    }
}

pub(crate) async fn dispatch_acp(
    cfg: OmsNextConfig,
    config_path: Option<PathBuf>,
    args: AcpArgs,
    profile: Option<&str>,
) -> OmsResult<()> {
    #[cfg(feature = "frontend-acp")]
    {
        let opts = build_launch_options_from_acp(&args, &cfg, config_path.as_deref(), profile)?;
        oms_next::acp::run_acp_stdio_server(cfg, config_path, opts).await
    }

    #[cfg(not(feature = "frontend-acp"))]
    {
        let _ = (cfg, config_path, args, profile);
        Err(oms_next::modules::format_enable_hint("frontend-acp", None))
    }
}

pub(crate) async fn dispatch_rpc(
    cfg: OmsNextConfig,
    config_path: Option<PathBuf>,
    args: RpcArgs,
    profile: Option<&str>,
) -> OmsResult<()> {
    #[cfg(feature = "frontend-rpc")]
    {
        let opts = build_launch_options_from_rpc(&args, &cfg, config_path.as_deref(), profile)?;
        oms_next::rpc::run_rpc_stdio_server(cfg, config_path, opts).await
    }

    #[cfg(not(feature = "frontend-rpc"))]
    {
        let _ = (cfg, config_path, args, profile);
        Err(oms_next::modules::format_enable_hint("frontend-rpc", None))
    }
}
