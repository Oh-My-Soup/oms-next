//! Fills in the requests of `oms-admin` from the command line options of `oms-next`.

use std::path::{Path, PathBuf};

use oms_admin::{
    build_commands::{self, BuildProfileRequest},
    context_scope::parse_context_scope,
    daemon_commands, gc_commands,
    grant_commands::{self, GrantRequest, RevokeRequest},
    marketplace_commands::{self, ImportMarketplaceRequest},
    oci_commands::{self, InstallOciRequest},
    profile_commands, project_move_commands, ps_commands,
    session_commands::{self, ImportV3Summary},
    session_move_commands::{self, MoveDatabasePaths, MoveRequest, RecoverMoveRequest},
    session_transfer_commands,
    store_commands::{self, InitDevRequest, InstallRequest, PublishDevRequest},
    tuf_commands::{self, InstallTufRequest, PublishTufRequest},
};
use oms_storage_sqlite::GarbageCollectOptions;

use crate::config::OmsResult;

pub fn run_store_init_dev(
    store_dir: &Path,
    key_out: &Path,
    pubkey_out: &Path,
    trust_root: &str,
    json_out: bool,
) -> OmsResult<()> {
    let request = InitDevRequest {
        store_dir,
        key_out,
        pubkey_out,
        trust_root,
    };
    store_commands::init_dev(&request, json_out)
}

pub fn run_store_publish_dev(
    store_dir: &Path,
    key_file: &Path,
    trust_root: &str,
    manifest: &Path,
    binary: &Path,
    target: Option<&str>,
    json_out: bool,
) -> OmsResult<()> {
    let request = PublishDevRequest {
        store_dir,
        key_file,
        trust_root,
        manifest,
        binary,
        target,
    };
    store_commands::publish_dev(&request, json_out)
}

#[expect(
    clippy::too_many_arguments,
    reason = "public entry point taking one parameter per command line option"
)]
pub async fn run_store_grant(
    data_dir: &Path,
    store_root: Option<&str>,
    pubkey: Option<&str>,
    repo_url: Option<&str>,
    bootstrap_root: Option<&Path>,
    offline: bool,
    trust_root: &str,
    module_id: &str,
    version: Option<&str>,
    context: &str,
    json_out: bool,
) -> OmsResult<()> {
    let request = GrantRequest {
        data_dir,
        store_root,
        pubkey,
        repo_url,
        bootstrap_root,
        offline,
        trust_root,
        module_id,
        version,
        context,
    };
    grant_commands::grant(&request, json_out).await
}

pub fn run_store_revoke(
    data_dir: &Path,
    module_id: &str,
    context: &str,
    json_out: bool,
) -> OmsResult<()> {
    let request = RevokeRequest {
        data_dir,
        module_id,
        context,
    };
    grant_commands::revoke(&request, json_out)
}

#[expect(
    clippy::too_many_arguments,
    reason = "public entry point taking one parameter per command line option"
)]
pub async fn run_store_install(
    module_id: &str,
    data_dir: &Path,
    store_root: &str,
    pubkey: &str,
    trust_root: &str,
    version: Option<&str>,
    context: &str,
    allow_ungranted: bool,
    json_out: bool,
) -> OmsResult<()> {
    let request = InstallRequest {
        module_id,
        data_dir,
        store_root,
        pubkey,
        trust_root,
        version,
        context,
        allow_ungranted,
    };
    store_commands::install(&request, json_out).await
}

pub fn run_profile_show(data_dir: &Path, context: &str, json_out: bool) -> OmsResult<()> {
    profile_commands::show(data_dir, context, "OMS Store Profile Summary:", json_out)
}

pub fn run_session_import_v3(
    data_dir: &Path,
    jsonl: &Path,
    session_id: u64,
    json_out: bool,
) -> OmsResult<()> {
    session_commands::import_v3(
        data_dir,
        jsonl,
        session_id,
        ImportV3Summary::Short,
        json_out,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "public entry point taking one parameter per command line option"
)]
pub fn run_session_move(
    source_db: &Path,
    dest_db: &Path,
    coordinator_db: &Path,
    session_id: u64,
    tx_id: Option<u64>,
    source_node_id: u64,
    dest_node_id: u64,
    new_writer_id: Option<u64>,
    json_out: bool,
) -> OmsResult<()> {
    let request = MoveRequest {
        databases: MoveDatabasePaths {
            source_db,
            dest_db,
            coordinator_db,
        },
        session_id,
        tx_id,
        source_node_id,
        dest_node_id,
        new_writer_id,
        reserve_error: "failed atomically reserving 2PC move tx_id",
    };
    session_move_commands::move_session(&request, json_out)
}

pub fn run_session_recover_move(
    source_db: &Path,
    dest_db: &Path,
    coordinator_db: &Path,
    tx_id: u64,
    fallback_writer_id: Option<u64>,
    json_out: bool,
) -> OmsResult<()> {
    let request = RecoverMoveRequest {
        databases: MoveDatabasePaths {
            source_db,
            dest_db,
            coordinator_db,
        },
        tx_id,
        fallback_writer_id,
    };
    session_move_commands::recover_move(&request, json_out)
}

#[expect(
    clippy::too_many_arguments,
    reason = "public entry point taking one parameter per command line option"
)]
pub fn run_build_profile(
    profile: &Path,
    output_dir: &Path,
    tcb_opt_in: Option<&Path>,
    compile: bool,
    release: bool,
    cargo_target_dir: Option<PathBuf>,
    signing_key_file: Option<&Path>,
    json_out: bool,
) -> OmsResult<()> {
    let request = BuildProfileRequest {
        profile,
        output_dir,
        tcb_opt_in,
        compile,
        release,
        cargo_target_dir,
        signing_key_file,
    };
    build_commands::build_profile(request, json_out)
}

#[expect(
    clippy::too_many_arguments,
    reason = "public entry point taking one parameter per command line option"
)]
pub fn run_build_operational_profile(
    profile: &Path,
    output_dir: &Path,
    tcb_opt_in: Option<&Path>,
    compile: bool,
    release: bool,
    cargo_target_dir: Option<PathBuf>,
    signing_key_file: Option<&Path>,
    json_out: bool,
) -> OmsResult<()> {
    let request = BuildProfileRequest {
        profile,
        output_dir,
        tcb_opt_in,
        compile,
        release,
        cargo_target_dir,
        signing_key_file,
    };
    build_commands::build_operational_profile(request, json_out).map(|_| ())
}

pub fn run_build_compute_tcb_digest(crate_dir: &Path, json_out: bool) -> OmsResult<()> {
    build_commands::compute_tcb_digest(crate_dir, json_out)
}

#[expect(
    clippy::too_many_arguments,
    reason = "public entry point taking one parameter per command line option"
)]
pub fn run_store_publish_tuf(
    repo_dir: &Path,
    trust_root: &str,
    key_out: &Path,
    pubkey_out: &Path,
    bootstrap_out: &Path,
    manifest: &Path,
    binary: &Path,
    target: Option<&str>,
    key_in: Option<&Path>,
    threshold: u64,
    expires_in_secs: u64,
    metadata_version: Option<u64>,
    json_out: bool,
) -> OmsResult<()> {
    let request = PublishTufRequest {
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
    };
    tuf_commands::publish_tuf(&request, json_out)
}

#[expect(
    clippy::too_many_arguments,
    reason = "public entry point taking one parameter per command line option"
)]
pub async fn run_store_install_tuf(
    module_id: &str,
    data_dir: &Path,
    repo_url: &str,
    bootstrap_root: &Path,
    trust_root: &str,
    offline: bool,
    version: Option<&str>,
    context: &str,
    allow_ungranted: bool,
    json_out: bool,
) -> OmsResult<()> {
    let request = InstallTufRequest {
        module_id,
        data_dir,
        repo_url,
        bootstrap_root,
        trust_root,
        offline,
        version,
        context,
        allow_ungranted,
    };
    tuf_commands::install_tuf(&request, json_out).await
}

#[expect(
    clippy::too_many_arguments,
    reason = "public entry point taking one parameter per command line option"
)]
pub async fn run_store_install_oci(
    oci_ref: &str,
    attestation_file: &Path,
    trust_root_id: &str,
    public_key_hex: &str,
    data_dir: &Path,
    project_dir: Option<&Path>,
    context: Option<&str>,
    allow_ungranted: bool,
    json_out: bool,
) -> OmsResult<()> {
    let request = InstallOciRequest {
        oci_ref,
        attestation_file,
        trust_root_id,
        public_key_hex,
        data_dir,
        project_dir,
        context,
        allow_ungranted,
    };
    oci_commands::install_oci(&request, json_out).await
}

pub fn run_store_import_marketplace(
    plugin_dir: &Path,
    store_dir: &Path,
    secret_key_file: &Path,
    publisher_id: Option<&str>,
    trust_root_id: Option<&str>,
    plugin_name: Option<&str>,
    json_out: bool,
) -> OmsResult<()> {
    let request = ImportMarketplaceRequest {
        plugin_dir,
        store_dir,
        secret_key_file,
        publisher_id,
        trust_root_id,
        plugin_name,
    };
    marketplace_commands::import_marketplace(&request, json_out)
}

pub async fn run_daemon_serve_with_options(
    socket: &Path,
    state_db: Option<&Path>,
    idle_timeout_ms: Option<u64>,
    json_out: bool,
) -> OmsResult<()> {
    daemon_commands::serve_with_options(socket, state_db, idle_timeout_ms, json_out).await
}

pub async fn run_ps_list(socket: &Path, json_out: bool) -> OmsResult<()> {
    ps_commands::list_units(socket, json_out).await.map(|_| ())
}

pub async fn run_ps_logs(
    socket: &Path,
    unit_id: &str,
    max_lines: usize,
    grep: Option<String>,
    json_out: bool,
) -> OmsResult<()> {
    ps_commands::unit_logs(socket, unit_id, max_lines, grep, json_out)
        .await
        .map(|_| ())
}

pub async fn run_ps_stop(socket: &Path, unit_id: &str, json_out: bool) -> OmsResult<()> {
    ps_commands::stop_unit(socket, unit_id, json_out)
        .await
        .map(|_| ())
}

pub async fn run_gc_cmd(
    data_dir: &Path,
    options: &GarbageCollectOptions,
    daemon_socket: Option<&Path>,
    json_out: bool,
) -> OmsResult<()> {
    gc_commands::run_gc_with_daemon(data_dir, options, daemon_socket, json_out)
        .await
        .map(|_| ())
}

pub fn run_project_move(
    data_dir: &Path,
    old_root: &Path,
    new_root: &Path,
    virtual_only: bool,
    json_out: bool,
) -> OmsResult<()> {
    project_move_commands::move_project(data_dir, old_root, new_root, virtual_only, json_out)
        .map(|_| ())
}

pub fn run_session_pack(
    data_dir: &Path,
    session_id: u64,
    out_path: &Path,
    json_out: bool,
) -> OmsResult<()> {
    session_transfer_commands::pack_session(data_dir, session_id, out_path, json_out).map(|_| ())
}

pub fn run_session_unpack(
    data_dir: &Path,
    archive_path: &Path,
    scope_override: Option<&str>,
    json_out: bool,
) -> OmsResult<()> {
    let parsed_scope = match scope_override {
        Some(raw) => Some(parse_context_scope(raw)?.0),
        None => None,
    };
    session_transfer_commands::unpack_session(data_dir, archive_path, parsed_scope, json_out)
        .map(|_| ())
}

pub async fn run_session_lease(
    data_dir: &Path,
    session_ids: &[u64],
    daemon_socket: Option<&Path>,
    json_out: bool,
) -> OmsResult<()> {
    session_transfer_commands::inspect_session_leases(
        data_dir,
        session_ids,
        daemon_socket,
        json_out,
    )
    .await
    .map(|_| ())
}
