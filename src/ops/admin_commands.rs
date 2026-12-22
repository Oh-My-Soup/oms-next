//! Fills in the requests of `oms-admin` from the command line options of `oms-next`.

use std::path::{Path, PathBuf};

use oms_admin::{
    build_commands::{self, BuildProfileRequest},
    grant_commands::{self, GrantRequest, RevokeRequest},
    profile_commands,
    session_commands::{self, ImportV3Summary},
    session_move_commands::{self, MoveDatabasePaths, MoveRequest, RecoverMoveRequest},
    store_commands::{self, InitDevRequest, InstallRequest, PublishDevRequest},
};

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
