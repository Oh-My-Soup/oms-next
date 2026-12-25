//! High-level signed store lifecycle commands: `store uninstall`, `store upgrade`, and
//! `store discover`.
//!
//! # Security Invariants
//! - `#![forbid(unsafe_code)]`
//! - `store discover` and `store upgrade` cryptographically verify the detached Ed25519
//!   `store-index.sig` BEFORE parsing or displaying any catalog metadata (`R20`, `CS-34`).
//! - `store uninstall` refuses symlinked activation pointers, removes the module from the active
//!   context lockfile, and revokes any active grants in `HostGrantStore` so live sessions refuse
//!   further calls immediately (`R21`).

#![forbid(unsafe_code)]
#![expect(clippy::print_stdout, reason = "command line output")]

use std::{fs, path::Path};

use oms_admin::{context_scope::parse_context_scope, json_output::print_json};
use oms_contracts::{StoreTrustRootId, TargetTriple};
use oms_store::{
    HostGrantStore, ProjectLockfile, SignedTargetEntry, StoreManager, TrustedStoreRoot,
    current_target_triple, execution_context_key,
};
use serde::Serialize;

use crate::config::{OmsResult, write_private_file};

#[derive(Debug, Serialize)]
struct StoreUninstallOutput {
    module_id: String,
    context_key: String,
    deactivated: bool,
    lockfile_updated: bool,
    revoked_grants: usize,
}

#[derive(Debug, Serialize)]
struct StoreDiscoverEntry {
    module_id: String,
    publisher_id: String,
    version: String,
    target_triple: String,
    transport: String,
    trust_class: String,
    artifact_digest: String,
    compatible_with_host: bool,
    requested_capabilities_count: usize,
}

#[derive(Debug, Serialize)]
struct StoreDiscoverOutput {
    trust_root_id: String,
    index_sha256: String,
    host_target: String,
    total_targets: usize,
    targets: Vec<StoreDiscoverEntry>,
}

#[derive(Debug, Serialize)]
struct StoreUpgradeOutput {
    module_id: String,
    context_key: String,
    previous_version: String,
    target_version: String,
    upgraded: bool,
    activated: bool,
    artifact_digest: String,
}

/// Deactivate an installed module in `context`, remove it from the context's `oms.lock`, and
/// revoke all active host grants for `(module_id, context)`.
pub fn run_store_uninstall(
    module_id: &str,
    data_dir: &Path,
    context: &str,
    json_out: bool,
) -> OmsResult<()> {
    let trimmed_id = module_id.trim();
    if trimmed_id.is_empty() {
        return Err("module_id must not be empty".to_owned());
    }
    let (scope, project_path) = parse_context_scope(context)?;
    let grant_store = HostGrantStore::open_for_data_dir(data_dir)
        .map_err(|error| format!("failed opening grants.sqlite: {error}"))?;
    if let Some(project) = project_path.as_deref() {
        grant_store
            .assert_outside_project(project)
            .map_err(|error| format!("unsafe grant store inside project: {error}"))?;
    }

    let store_mgr = StoreManager::new(data_dir.to_path_buf(), grant_store.clone());
    let pointer_path = store_mgr.active_pointer_path(trimmed_id, &scope);
    let mut deactivated = false;
    match fs::symlink_metadata(&pointer_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing symlinked activation pointer `{}`",
                    pointer_path.display()
                ));
            }
            fs::remove_file(&pointer_path).map_err(|error| {
                format!(
                    "failed removing active pointer `{}`: {error}",
                    pointer_path.display()
                )
            })?;
            deactivated = true;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "failed inspecting active pointer `{}`: {error}",
                pointer_path.display()
            ));
        }
    }

    let lockfile_path = store_mgr.lockfile_path_for_context(&scope);
    let mut lockfile_updated = false;
    if lockfile_path.exists() {
        let mut lockfile = ProjectLockfile::load_from_path(&lockfile_path).map_err(|error| {
            format!(
                "failed reading context lockfile `{}`: {error}",
                lockfile_path.display()
            )
        })?;
        let before = lockfile.modules.len();
        lockfile
            .modules
            .retain(|entry| entry.module_id.as_str() != trimmed_id);
        if lockfile.modules.len() != before {
            let rendered = lockfile
                .to_toml_string()
                .map_err(|error| format!("failed serializing updated lockfile: {error}"))?;
            write_private_file(&lockfile_path, rendered.as_bytes())?;
            lockfile_updated = true;
        }
    }

    let revoked = grant_store
        .revoke_module(trimmed_id, &scope)
        .map_err(|error| format!("failed revoking grants for `{trimmed_id}`: {error}"))?;
    let revoked_grants = revoked.len();

    if !deactivated && !lockfile_updated && revoked_grants == 0 {
        return Err(format!(
            "module `{trimmed_id}` is not installed or granted in context `{}`",
            execution_context_key(&scope)
        ));
    }

    let out = StoreUninstallOutput {
        module_id: trimmed_id.to_owned(),
        context_key: execution_context_key(&scope),
        deactivated,
        lockfile_updated,
        revoked_grants,
    };
    if json_out {
        return print_json(&out);
    }
    println!("Uninstalled store module `{}`:", out.module_id);
    println!("  context_key      : {}", out.context_key);
    println!("  deactivated      : {}", out.deactivated);
    println!("  lockfile_updated : {}", out.lockfile_updated);
    println!("  revoked_grants   : {}", out.revoked_grants);
    Ok(())
}

/// Cryptographically verify a local signed store index and list available module targets.
pub fn run_store_discover(
    store_root: &str,
    pubkey: &str,
    trust_root: &str,
    filter: Option<&str>,
    json_out: bool,
) -> OmsResult<()> {
    let trusted = open_verified_root(store_root, pubkey, trust_root)?;
    let verified = trusted
        .load_verified_index()
        .map_err(|error| format!("store index verification failed: {error}"))?;
    let host = current_target_triple();
    let needle = filter
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_ascii_lowercase);

    let targets: Vec<StoreDiscoverEntry> = verified
        .index
        .targets
        .iter()
        .filter(|target| {
            needle.as_ref().is_none_or(|pattern| {
                target
                    .module_id
                    .as_str()
                    .to_ascii_lowercase()
                    .contains(pattern)
                    || target
                        .publisher_id
                        .as_str()
                        .to_ascii_lowercase()
                        .contains(pattern)
            })
        })
        .map(|target| StoreDiscoverEntry {
            module_id: target.module_id.as_str().to_owned(),
            publisher_id: target.publisher_id.as_str().to_owned(),
            version: target.version.to_string(),
            target_triple: target.target_triple.as_str().to_owned(),
            transport: format!("{:?}", target.transport),
            trust_class: format!("{:?}", target.trust_class),
            artifact_digest: target.artifact_digest.as_hex().to_owned(),
            compatible_with_host: target_compatible_with_host(target, &host),
            requested_capabilities_count: target.requested_capabilities.len(),
        })
        .collect();

    let out = StoreDiscoverOutput {
        trust_root_id: verified.index.store_trust_root_id.as_str().to_owned(),
        index_sha256: verified.index_sha256.as_hex().to_owned(),
        host_target: host.as_str().to_owned(),
        total_targets: targets.len(),
        targets,
    };

    if json_out {
        return print_json(&out);
    }
    println!(
        "Verified Store Catalog (`{}`, {} target(s), host={}):",
        out.trust_root_id, out.total_targets, out.host_target
    );
    for entry in &out.targets {
        let compat = if entry.compatible_with_host {
            "compatible"
        } else {
            "other-target"
        };
        println!(
            "  {:<24} v{:<10} {:<26} [{}] caps={}",
            entry.module_id,
            entry.version,
            entry.target_triple,
            compat,
            entry.requested_capabilities_count
        );
    }
    Ok(())
}

/// Upgrade an installed module in `context` to the newest compatible version published in a
/// verified signed local store (preserving explicit context-bound grant requirements).
#[expect(
    clippy::too_many_arguments,
    reason = "public CLI entrypoint taking one parameter per command line option"
)]
pub async fn run_store_upgrade(
    module_id: &str,
    data_dir: &Path,
    store_root: &str,
    pubkey: &str,
    trust_root: &str,
    context: &str,
    allow_ungranted: bool,
    json_out: bool,
) -> OmsResult<()> {
    let trimmed_id = module_id.trim();
    if trimmed_id.is_empty() {
        return Err("module_id must not be empty".to_owned());
    }
    let (scope, project_path) = parse_context_scope(context)?;
    let grant_store = HostGrantStore::open_for_data_dir(data_dir)
        .map_err(|error| format!("failed opening grants.sqlite: {error}"))?;
    if let Some(project) = project_path.as_deref() {
        grant_store
            .assert_outside_project(project)
            .map_err(|error| format!("unsafe grant store inside project: {error}"))?;
    }
    let store_mgr = StoreManager::new(data_dir.to_path_buf(), grant_store.clone());
    let active = store_mgr
        .active_module(trimmed_id, &scope)
        .map_err(|error| {
            format!("cannot upgrade `{trimmed_id}` because it is not currently active: {error}")
        })?;

    let trusted = open_verified_root(store_root, pubkey, trust_root)?;
    let verified = trusted
        .load_verified_index()
        .map_err(|error| format!("store index verification failed: {error}"))?;
    let host = current_target_triple();
    let newest = verified
        .index
        .targets
        .iter()
        .filter(|target| {
            target.module_id.as_str() == trimmed_id && target_compatible_with_host(target, &host)
        })
        .max_by(|left, right| left.version.cmp(&right.version))
        .ok_or_else(|| {
            format!(
                "no compatible target for `{trimmed_id}` (host `{}`) found in verified store",
                host.as_str()
            )
        })?;

    let current_ver = active.identity.version.clone();
    if newest.version <= current_ver && newest.artifact_digest == active.identity.artifact_digest {
        let out = StoreUpgradeOutput {
            module_id: trimmed_id.to_owned(),
            context_key: execution_context_key(&scope),
            previous_version: current_ver.to_string(),
            target_version: newest.version.to_string(),
            upgraded: false,
            activated: true,
            artifact_digest: active.identity.artifact_digest.as_hex().to_owned(),
        };
        if json_out {
            return print_json(&out);
        }
        println!(
            "Module `{}` is already up to date at v{}.",
            out.module_id, out.target_version
        );
        return Ok(());
    }

    let policy_epoch = grant_store
        .current_policy_epoch()
        .map_err(|error| format!("failed reading policy_epoch: {error}"))?;
    let newest_version = newest.version.to_string();
    let installed = store_mgr
        .install_from_local_store(
            &trusted,
            trimmed_id,
            Some(newest_version.as_str()),
            &scope,
            policy_epoch,
            allow_ungranted,
        )
        .await
        .map_err(|error| format!("module upgrade failed: {error}"))?;

    let out = StoreUpgradeOutput {
        module_id: trimmed_id.to_owned(),
        context_key: execution_context_key(&scope),
        previous_version: current_ver.to_string(),
        target_version: installed.identity.version.to_string(),
        upgraded: true,
        activated: installed.activated,
        artifact_digest: installed.identity.artifact_digest.as_hex().to_owned(),
    };
    if json_out {
        return print_json(&out);
    }
    println!(
        "Upgraded `{}`: v{} -> v{} (activated={})",
        out.module_id, out.previous_version, out.target_version, out.activated
    );
    Ok(())
}

fn open_verified_root(
    store_root: &str,
    pubkey: &str,
    trust_root: &str,
) -> OmsResult<TrustedStoreRoot> {
    let root_id = StoreTrustRootId::new(trust_root.trim())
        .map_err(|error| format!("invalid --trust-root `{trust_root}`: {error}"))?;
    let key_hex = load_pubkey_hex(pubkey)?;
    TrustedStoreRoot::new(root_id, store_root.trim(), key_hex)
        .map_err(|error| format!("invalid store root configuration: {error}"))
}

fn load_pubkey_hex(raw: &str) -> OmsResult<String> {
    let trimmed = raw.trim();
    let candidate = Path::new(trimmed);
    if candidate.is_file() {
        let content = fs::read_to_string(candidate).map_err(|error| {
            format!(
                "failed reading pubkey file `{}`: {error}",
                candidate.display()
            )
        })?;
        return Ok(content.trim().to_owned());
    }
    Ok(trimmed.to_owned())
}

fn target_compatible_with_host(target: &SignedTargetEntry, host: &TargetTriple) -> bool {
    &target.target_triple == host
        || (target.transport == oms_contracts::ModuleTransport::WasmComponent
            && target.target_triple.as_str() == "wasm32-wasip2")
}
