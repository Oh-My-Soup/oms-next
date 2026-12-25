//! Administrative subcommand dispatch for `store`, `session`, `daemon`, `ps`, `gc`, `mv`, and `build`.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use oms_admin::json_output::print_json;
use oms_next::{
    config::{OmsNextConfig, OmsResult},
    daemon_client::{connect_or_auto_spawn, resolve_daemon_socket},
    ops::{
        run_build_compute_tcb_digest, run_build_operational_profile, run_build_profile,
        run_daemon_ping, run_daemon_serve_with_options, run_gc_cmd, run_profile_show,
        run_project_move, run_ps_list, run_ps_logs, run_ps_stop, run_session_export_v4,
        run_session_import_v3, run_session_import_v4, run_session_lease, run_session_list,
        run_session_move, run_session_pack, run_session_recover_move, run_session_unpack,
        run_store_discover, run_store_grant, run_store_import_marketplace, run_store_init_dev,
        run_store_install, run_store_install_oci, run_store_install_tuf, run_store_publish_dev,
        run_store_publish_tuf, run_store_revoke, run_store_uninstall, run_store_upgrade,
        run_store_verify,
    },
};

use crate::{
    cli::admin_args::{
        BuildArgs, BuildSubcommands, DaemonCommands, GcArgs, MvArgs, PsArgs, PsCommands,
        SessionCommands, StoreCommands,
    },
    default_workspace,
    dispatch_frontends::safe_data_dir_for_workspace,
};

fn resolve_data_dir(
    explicit: Option<PathBuf>,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
    profile: Option<&str>,
) -> OmsResult<PathBuf> {
    let workspace = default_workspace();
    safe_data_dir_for_workspace(explicit, cfg, config_path, &workspace, profile)
}

fn resolve_data_dir_with_extra_workspace(
    explicit: Option<PathBuf>,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
    extra_workspace: Option<&Path>,
    profile: Option<&str>,
) -> OmsResult<PathBuf> {
    if explicit.is_some() {
        return resolve_data_dir(explicit, cfg, config_path, profile);
    }
    let cwd = default_workspace();
    if cfg.safe_configured_data_dir(config_path, &cwd).is_some() {
        if let Some(ws) = extra_workspace {
            return safe_data_dir_for_workspace(None, cfg, config_path, ws, profile);
        }
    }
    safe_data_dir_for_workspace(None, cfg, config_path, &cwd, profile)
}

pub(crate) async fn dispatch_store(
    command: StoreCommands,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
    profile: Option<&str>,
    json_out: bool,
) -> OmsResult<()> {
    match command {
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
        StoreCommands::PublishTuf {
            repo_dir,
            trust_root,
            key_out,
            pubkey_out,
            bootstrap_out,
            manifest,
            binary,
            target,
            key_in,
            threshold,
            expires_in_secs,
            metadata_version,
        } => run_store_publish_tuf(
            &repo_dir,
            &trust_root,
            &key_out,
            &pubkey_out,
            &bootstrap_out,
            &manifest,
            &binary,
            target.as_deref(),
            key_in.as_deref(),
            threshold,
            expires_in_secs,
            metadata_version,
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
            let dir = resolve_data_dir(data_dir, cfg, config_path, profile)?;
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
            let dir = resolve_data_dir(data_dir, cfg, config_path, profile)?;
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
            let dir = resolve_data_dir(data_dir, cfg, config_path, profile)?;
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
        StoreCommands::InstallTuf {
            module_id,
            data_dir,
            repo_url,
            bootstrap_root,
            trust_root,
            offline,
            version,
            context,
            allow_ungranted,
        } => {
            let dir = resolve_data_dir(data_dir, cfg, config_path, profile)?;
            run_store_install_tuf(
                &module_id,
                &dir,
                &repo_url,
                &bootstrap_root,
                &trust_root,
                offline,
                version.as_deref(),
                &context,
                allow_ungranted,
                json_out,
            )
            .await
        }
        StoreCommands::InstallOci {
            oci_ref,
            attestation_file,
            trust_root_id,
            public_key_hex,
            data_dir,
            project_dir,
            context,
            allow_ungranted,
        } => {
            let dir = resolve_data_dir_with_extra_workspace(
                data_dir,
                cfg,
                config_path,
                project_dir.as_deref(),
                profile,
            )?;
            run_store_install_oci(
                &oci_ref,
                &attestation_file,
                &trust_root_id,
                &public_key_hex,
                &dir,
                project_dir.as_deref(),
                context.as_deref(),
                allow_ungranted,
                json_out,
            )
            .await
        }
        StoreCommands::ImportMarketplace {
            plugin_dir,
            store_dir,
            secret_key_file,
            publisher_id,
            trust_root_id,
            plugin_name,
        } => run_store_import_marketplace(
            &plugin_dir,
            &store_dir,
            &secret_key_file,
            publisher_id.as_deref(),
            trust_root_id.as_deref(),
            plugin_name.as_deref(),
            json_out,
        ),
        StoreCommands::Uninstall {
            module_id,
            data_dir,
            context,
        } => {
            let dir = resolve_data_dir(data_dir, cfg, config_path, profile)?;
            run_store_uninstall(&module_id, &dir, &context, json_out)
        }
        StoreCommands::Upgrade {
            module_id,
            data_dir,
            store_root,
            pubkey,
            trust_root,
            context,
            allow_ungranted,
        } => {
            let dir = resolve_data_dir(data_dir, cfg, config_path, profile)?;
            run_store_upgrade(
                &module_id,
                &dir,
                &store_root,
                &pubkey,
                &trust_root,
                &context,
                allow_ungranted,
                json_out,
            )
            .await
        }
        StoreCommands::Discover {
            store_root,
            pubkey,
            trust_root,
            filter,
        } => run_store_discover(
            &store_root,
            &pubkey,
            &trust_root,
            filter.as_deref(),
            json_out,
        ),
        StoreCommands::Verify {
            module_id,
            data_dir,
            context,
        } => {
            let dir = resolve_data_dir(data_dir, cfg, config_path, profile)?;
            run_store_verify(&module_id, &dir, &context, json_out)
        }
        StoreCommands::Profile { data_dir, context } => {
            let dir = resolve_data_dir(data_dir, cfg, config_path, profile)?;
            run_profile_show(&dir, &context, json_out)
        }
    }
}

pub(crate) async fn dispatch_session(
    command: SessionCommands,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
    profile: Option<&str>,
    json_out: bool,
) -> OmsResult<()> {
    match command {
        SessionCommands::List {
            data_dir,
            limit,
            offset,
        } => {
            let dir = resolve_data_dir(data_dir, cfg, config_path, profile)?;
            run_session_list(&dir, limit, offset, json_out).await
        }
        SessionCommands::ImportV3 {
            data_dir,
            jsonl,
            session_id,
        } => {
            let dir = resolve_data_dir(data_dir, cfg, config_path, profile)?;
            run_session_import_v3(&dir, &jsonl, session_id, json_out)
        }
        SessionCommands::ExportV4 {
            data_dir,
            session_id,
            out,
        } => {
            let dir = resolve_data_dir(data_dir, cfg, config_path, profile)?;
            run_session_export_v4(&dir, session_id, out.as_deref(), json_out)
        }
        SessionCommands::ImportV4 { data_dir, jsonl } => {
            let dir = resolve_data_dir(data_dir, cfg, config_path, profile)?;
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
        SessionCommands::Pack {
            data_dir,
            session_id,
            out,
        } => {
            let dir = resolve_data_dir(data_dir, cfg, config_path, profile)?;
            run_session_pack(&dir, session_id, &out, json_out)
        }
        SessionCommands::Unpack {
            data_dir,
            archive,
            scope,
        } => {
            let dir = resolve_data_dir(data_dir, cfg, config_path, profile)?;
            run_session_unpack(&dir, &archive, scope.as_deref(), json_out)
        }
        SessionCommands::Lease {
            data_dir,
            session_ids,
            daemon_socket,
        } => {
            let dir = resolve_data_dir(data_dir, cfg, config_path, profile)?;
            run_session_lease(&dir, &session_ids, daemon_socket.as_deref(), json_out).await
        }
    }
}

#[expect(clippy::print_stdout, reason = "command line output")]
pub(crate) async fn dispatch_daemon(command: DaemonCommands, json_out: bool) -> OmsResult<()> {
    match command {
        DaemonCommands::Serve {
            socket,
            state_db,
            idle_timeout_ms,
        } => {
            let resolved_socket = resolve_daemon_socket(socket.as_deref())?;
            run_daemon_serve_with_options(
                &resolved_socket,
                state_db.as_deref(),
                idle_timeout_ms,
                json_out,
            )
            .await
        }
        DaemonCommands::Ping { socket, auto_spawn } => {
            let resolved_socket = resolve_daemon_socket(socket.as_deref())?;
            if auto_spawn {
                let mut client = connect_or_auto_spawn(Some(&resolved_socket), None).await?;
                let daemon_pid = client
                    .ping()
                    .await
                    .map_err(|error| format!("daemon ping failed: {error}"))?;
                if json_out {
                    print_json(&serde_json::json!({
                        "status": "ok",
                        "socket": resolved_socket,
                        "daemon_pid": daemon_pid,
                    }))?;
                } else {
                    println!(
                        "OMS daemon alive at {} (pid={daemon_pid})",
                        resolved_socket.display()
                    );
                }
                Ok(())
            } else {
                run_daemon_ping(&resolved_socket, json_out).await
            }
        }
    }
}

pub(crate) async fn dispatch_ps(args: PsArgs, json_out: bool) -> OmsResult<()> {
    let socket = resolve_daemon_socket(args.socket.as_deref())?;
    match args.command.unwrap_or(PsCommands::List) {
        PsCommands::List => run_ps_list(&socket, json_out).await,
        PsCommands::Logs {
            unit_id,
            lines,
            grep,
        } => run_ps_logs(&socket, &unit_id, lines, grep, json_out).await,
        PsCommands::Stop { unit_id } => run_ps_stop(&socket, &unit_id, json_out).await,
    }
}

pub(crate) async fn dispatch_gc(
    args: GcArgs,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
    profile: Option<&str>,
    json_out: bool,
) -> OmsResult<()> {
    let dir = resolve_data_dir(args.data_dir, cfg, config_path, profile)?;
    let options = oms_storage_sqlite::GarbageCollectOptions {
        dry_run: !args.apply,
        strip_replay_payloads: args.strip_replays,
        delete_older_than_days: args.delete_older_than_days,
        checkpoint_wal: args.checkpoint_wal,
        ..oms_storage_sqlite::GarbageCollectOptions::default()
    };
    run_gc_cmd(&dir, &options, args.daemon_socket.as_deref(), json_out).await
}

pub(crate) fn dispatch_mv(
    args: MvArgs,
    cfg: &OmsNextConfig,
    config_path: Option<&Path>,
    profile: Option<&str>,
    json_out: bool,
) -> OmsResult<()> {
    let dir = resolve_data_dir_with_extra_workspace(
        args.data_dir,
        cfg,
        config_path,
        Some(args.source.as_path()),
        profile,
    )?;
    run_project_move(
        &dir,
        &args.source,
        &args.destination,
        args.virtual_only,
        json_out,
    )
}

pub(crate) fn dispatch_build(args: BuildArgs, json_out: bool) -> OmsResult<()> {
    if let Some(BuildSubcommands::ComputeTcbDigest { crate_dir }) = args.subcommand {
        return run_build_compute_tcb_digest(&crate_dir, json_out);
    }
    if let Some(crate_dir) = args.compute_tcb_digest {
        return run_build_compute_tcb_digest(&crate_dir, json_out);
    }
    let profile = args.profile.ok_or_else(|| {
        "specify `--profile <oms-profile.toml>` or `oms-next build compute-tcb-digest --crate-dir <dir>`"
            .to_owned()
    })?;
    let output = args.output.ok_or_else(|| {
        "specify `--output <dir>` when assembling a static profile binary".to_owned()
    })?;
    if args.operational {
        run_build_operational_profile(
            &profile,
            &output,
            args.tcb_opt_in.as_deref(),
            args.compile,
            args.release,
            args.cargo_target_dir,
            args.signing_key_file.as_deref(),
            json_out,
        )
    } else {
        run_build_profile(
            &profile,
            &output,
            args.tcb_opt_in.as_deref(),
            args.compile,
            args.release,
            args.cargo_target_dir,
            args.signing_key_file.as_deref(),
            json_out,
        )
    }
}
