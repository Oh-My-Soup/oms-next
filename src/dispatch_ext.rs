//! Opt-in extension subcommand dispatchers (`worktree`/`wt`, `commit`, `jobs`, `schedule`,
//! `secrets`, `stats`, `toks`, `ttsr`, `import`, `export-html`, `anonymize`, `archive`,
//! `service`, `update`, and `skills`).

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use oms_next::{
    config::{OmsNextConfig, OmsResult},
    ext_commands::{
        ArchiveAction, ScheduleAction, SecretsAction, SkillsAction, TtsrAction, WorktreeAction,
        run_a2a_cmd, run_anonymize_cmd, run_archive_cmd, run_commit_cmd, run_export_html_cmd,
        run_import_cmd, run_jobs_cmd, run_schedule_cmd, run_secrets_cmd, run_service_generate_cmd,
        run_skills_cmd, run_stats_cmd, run_toks_cmd, run_ttsr_cmd, run_update_cmd,
        run_worktree_cmd,
    },
};

use crate::{
    cli::ext_args::{
        A2aArgs, AnonymizeArgs, ArchiveArgs, ArchiveSubcommands, CommitArgs, ExportHtmlArgs,
        ImportArgs, JobsArgs, ScheduleArgs, ScheduleSubcommands, SecretsArgs, SecretsSubcommands,
        ServiceArgs, ServiceSubcommands, SkillsArgs, SkillsSubcommands, StatsArgs, ToksArgs,
        TtsrArgs, TtsrSubcommands, UpdateArgs, WorktreeArgs, WorktreeSubcommands,
    },
    default_workspace,
    dispatch_frontends::safe_data_dir_for_workspace,
};

fn resolve_ext_data_dir(
    explicit: Option<PathBuf>,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
    workspace: &Path,
    profile: Option<&str>,
) -> OmsResult<PathBuf> {
    safe_data_dir_for_workspace(explicit, cfg, config_path, workspace, profile)
}

pub(crate) async fn dispatch_worktree(
    args: WorktreeArgs,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
    profile: Option<&str>,
    json_out: bool,
) -> OmsResult<()> {
    let workspace = args.workspace.unwrap_or_else(default_workspace);
    let data_dir = resolve_ext_data_dir(args.data_dir, cfg, config_path, &workspace, profile)?;
    let action = match args.command {
        WorktreeSubcommands::List => WorktreeAction::List,
        WorktreeSubcommands::Add { branch } => WorktreeAction::Add { branch },
        WorktreeSubcommands::Remove {
            id,
            delete_branch,
            force,
        } => WorktreeAction::Remove {
            id,
            delete_branch,
            force,
        },
        WorktreeSubcommands::Clear { all, dry_run } => WorktreeAction::Clear { all, dry_run },
    };
    run_worktree_cmd(&workspace, &data_dir, action, json_out).await
}

pub(crate) async fn dispatch_commit(args: CommitArgs, json_out: bool) -> OmsResult<()> {
    let workspace = args.workspace.unwrap_or_else(default_workspace);
    run_commit_cmd(
        &workspace,
        args.message.as_deref(),
        args.all,
        args.dry_run,
        json_out,
    )
    .await
}

pub(crate) fn dispatch_jobs(
    args: JobsArgs,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
    profile: Option<&str>,
    json_out: bool,
) -> OmsResult<()> {
    let workspace = default_workspace();
    let data_dir = resolve_ext_data_dir(args.data_dir, cfg, config_path, &workspace, profile)?;
    run_jobs_cmd(&data_dir, &args.action, json_out)
}

pub(crate) fn dispatch_schedule(
    args: ScheduleArgs,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
    profile: Option<&str>,
    json_out: bool,
) -> OmsResult<()> {
    let workspace = default_workspace();
    let data_dir = resolve_ext_data_dir(args.data_dir, cfg, config_path, &workspace, profile)?;
    let action = match args.command {
        ScheduleSubcommands::List { session_id } => ScheduleAction::List { session_id },
        ScheduleSubcommands::Cancel { id } => ScheduleAction::Cancel { id },
    };
    run_schedule_cmd(&data_dir, action, json_out)
}

pub(crate) fn dispatch_secrets(
    args: SecretsArgs,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
    profile: Option<&str>,
    json_out: bool,
) -> OmsResult<()> {
    let workspace = args.workspace.unwrap_or_else(default_workspace);
    let data_dir = resolve_ext_data_dir(args.data_dir, cfg, config_path, &workspace, profile)?;
    let action = match args.command {
        SecretsSubcommands::List => SecretsAction::List,
        SecretsSubcommands::Set {
            name,
            stdin,
            description,
        } => SecretsAction::Set {
            name,
            from_stdin: stdin,
            description,
        },
        SecretsSubcommands::Delete { name } => SecretsAction::Delete { name },
        SecretsSubcommands::Rename { old_name, new_name } => {
            SecretsAction::Rename { old_name, new_name }
        }
        SecretsSubcommands::Scan {
            path,
            env,
            no_entropy,
        } => SecretsAction::Scan {
            path,
            include_env: env,
            include_high_entropy: !no_entropy,
        },
        SecretsSubcommands::Status => SecretsAction::Status,
    };
    run_secrets_cmd(&workspace, &data_dir, action, json_out)
}

pub(crate) fn dispatch_stats(
    args: StatsArgs,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
    profile: Option<&str>,
    json_out: bool,
) -> OmsResult<()> {
    let workspace = default_workspace();
    let data_dir = resolve_ext_data_dir(args.data_dir, cfg, config_path, &workspace, profile)?;
    run_stats_cmd(
        &data_dir,
        args.provider.as_deref(),
        args.html.as_deref(),
        json_out,
    )
}

pub(crate) fn dispatch_toks(args: &ToksArgs, json_out: bool) -> OmsResult<()> {
    run_toks_cmd(args.path.as_deref(), json_out)
}

pub(crate) fn dispatch_ttsr(
    args: TtsrArgs,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
    profile: Option<&str>,
    json_out: bool,
) -> OmsResult<()> {
    let workspace = args.workspace.unwrap_or_else(default_workspace);
    let data_dir = resolve_ext_data_dir(args.data_dir, cfg, config_path, &workspace, profile)?;
    let action = match args.command {
        TtsrSubcommands::List => TtsrAction::List,
        TtsrSubcommands::Test { snippet, tool } => TtsrAction::Test { snippet, tool },
    };
    run_ttsr_cmd(&workspace, &data_dir, action, json_out)
}

pub(crate) fn dispatch_import(args: &ImportArgs, json_out: bool) -> OmsResult<()> {
    run_import_cmd(&args.from, &args.path, args.out.as_deref(), json_out)
}

pub(crate) fn dispatch_export_html(
    args: ExportHtmlArgs,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
    profile: Option<&str>,
    json_out: bool,
) -> OmsResult<()> {
    let workspace = default_workspace();
    let data_dir = resolve_ext_data_dir(args.data_dir, cfg, config_path, &workspace, profile)?;
    run_export_html_cmd(&data_dir, args.session_id, &args.out, &args.theme, json_out)
}

pub(crate) fn dispatch_anonymize(args: &AnonymizeArgs, json_out: bool) -> OmsResult<()> {
    run_anonymize_cmd(&args.path, &args.out, args.salt.as_deref(), json_out)
}

pub(crate) fn dispatch_archive(
    args: ArchiveArgs,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
    profile: Option<&str>,
    json_out: bool,
) -> OmsResult<()> {
    let workspace = default_workspace();
    let data_dir = resolve_ext_data_dir(args.data_dir, cfg, config_path, &workspace, profile)?;
    let action = match args.command {
        ArchiveSubcommands::Index { path, project } => ArchiveAction::Index { path, project },
        ArchiveSubcommands::Search { query, limit } => ArchiveAction::Search { query, limit },
        ArchiveSubcommands::Stats => ArchiveAction::Stats,
    };
    run_archive_cmd(&data_dir, action, json_out)
}

pub(crate) fn dispatch_service(args: ServiceArgs, json_out: bool) -> OmsResult<()> {
    match args.command {
        ServiceSubcommands::Generate { platform, id, out } => {
            run_service_generate_cmd(platform.as_deref(), &id, out.as_deref(), json_out)
        }
    }
}

pub(crate) async fn dispatch_update(args: UpdateArgs, json_out: bool) -> OmsResult<()> {
    run_update_cmd(args.check, args.repo.as_deref(), json_out).await
}

pub(crate) fn dispatch_skills(
    args: SkillsArgs,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
    profile: Option<&str>,
    json_out: bool,
) -> OmsResult<()> {
    let workspace = default_workspace();
    let skills_root = match args.skills_dir {
        Some(dir) => dir,
        None => resolve_ext_data_dir(args.data_dir, cfg, config_path, &workspace, profile)?
            .join("skills"),
    };
    let action = match args.command {
        SkillsSubcommands::List => SkillsAction::List,
        SkillsSubcommands::Inspect { name } => SkillsAction::Inspect { name },
        SkillsSubcommands::Enable { name } => SkillsAction::Enable { name },
        SkillsSubcommands::Disable { name } => SkillsAction::Disable { name },
        SkillsSubcommands::Remove { name } => SkillsAction::Remove { name },
        SkillsSubcommands::Install { dir, force } => SkillsAction::Install { dir, force },
    };
    run_skills_cmd(&skills_root, action, json_out)
}

pub(crate) async fn dispatch_a2a(args: A2aArgs) -> OmsResult<()> {
    run_a2a_cmd(&args.args).await
}
