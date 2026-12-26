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
    if newest.version < current_ver {
        return Err(format!(
            "refusing downgrade of `{trimmed_id}` from v{current_ver} to v{} (R20 anti-rollback)",
            newest.version
        ));
    }
    if newest.version == current_ver && newest.artifact_digest == active.identity.artifact_digest {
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
    TrustedStoreRoot::new(root_id, key_hex, store_root.trim())
        .map_err(|error| format!("invalid store root configuration: {error}"))
}

fn load_pubkey_hex(raw: &str) -> OmsResult<String> {
    use std::io::Read as _;

    const MAX_PUBKEY_FILE_BYTES: u64 = 4096;
    let trimmed = raw.trim();
    let candidate = Path::new(trimmed);
    if candidate.is_file() {
        let file = fs::File::open(candidate).map_err(|error| {
            format!(
                "failed opening pubkey file `{}`: {error}",
                candidate.display()
            )
        })?;
        let mut buf = Vec::new();
        file.take(MAX_PUBKEY_FILE_BYTES.saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(|error| {
                format!(
                    "failed reading pubkey file `{}`: {error}",
                    candidate.display()
                )
            })?;
        if buf.len() as u64 > MAX_PUBKEY_FILE_BYTES {
            return Err(format!(
                "pubkey file `{}` exceeds maximum size of {MAX_PUBKEY_FILE_BYTES} bytes",
                candidate.display()
            ));
        }
        let content = String::from_utf8(buf).map_err(|error| {
            format!(
                "pubkey file `{}` is not valid UTF-8: {error}",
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

#[cfg(test)]
mod tests {
    use oms_contracts::{
        ArtifactDigest, ContentDigest, ExecutionContextScope, ModuleId, ModuleIdentity,
        ModuleTransport, PolicyEpoch, PublisherId, RelativeResourcePath, TrustClass,
    };
    use oms_store::ActiveModulePointer;

    use super::*;
    use crate::ops::{run_store_init_dev, run_store_publish_dev};

    #[tokio::test]
    async fn store_upgrade_refuses_downgrade_to_lower_version_with_different_digest() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "oms-next-store-downgrade-{}-{nanos}",
            std::process::id()
        ));
        let data_dir = dir.join("data");
        let store_v1 = dir.join("store-v1");
        fs::create_dir_all(&data_dir).unwrap();

        // Seed an active v2.0.0 module pointer in `data_dir`.
        let grant_store = HostGrantStore::open_for_data_dir(&data_dir).unwrap();
        let store_mgr = StoreManager::new(data_dir.clone(), grant_store);
        let pointer_path =
            store_mgr.active_pointer_path("acme/demo-tool", &ExecutionContextScope::UserGlobal);
        // Release the SQLite grant-store handle before running the upgrade and removing `dir` on Windows.
        drop(store_mgr);
        fs::create_dir_all(pointer_path.parent().unwrap()).unwrap();
        let active_v2 = ActiveModulePointer {
            identity: ModuleIdentity {
                store_trust_root_id: StoreTrustRootId::new("test-root").unwrap(),
                publisher_id: PublisherId::new("acme-dev").unwrap(),
                module_id: ModuleId::new("acme/demo-tool").unwrap(),
                version: semver::Version::new(2, 0, 0),
                target_triple: TargetTriple::new("wasm32-wasip2").unwrap(),
                transport: ModuleTransport::WasmComponent,
                artifact_digest: ArtifactDigest::sha256_of(b"v2-active-artifact-bytes"),
            },
            trust_class: TrustClass::ConfinedComponent,
            entrypoint_rel_path: RelativeResourcePath::parse("demo.wasm").unwrap(),
            manifest_sha256: ContentDigest::sha256_of(b"v2-manifest"),
            requested_capabilities: Vec::new(),
            discovered_tools: Vec::new(),
            policy_epoch: PolicyEpoch::initial(),
            activated_at_unix_secs: 1_700_000_000,
        };
        fs::write(
            &pointer_path,
            serde_json::to_string_pretty(&active_v2).unwrap(),
        )
        .unwrap();

        // Build a cryptographically signed verified store containing only older v1.0.0 with a
        // different artifact digest.
        let key_v1 = dir.join("key-v1.hex");
        let pub_v1 = dir.join("pub-v1.hex");
        run_store_init_dev(&store_v1, &key_v1, &pub_v1, "test-root", false).unwrap();
        let manifest_v1 = dir.join("manifest-v1.toml");
        let bin_v1 = dir.join("mod-v1.wasm");
        fs::write(&bin_v1, b"\x00asm\x0d\x00\x01\x00v1-older").unwrap();
        fs::write(
            &manifest_v1,
            r#"manifest_schema_version = "0.1.0"
module_id = "acme/demo-tool"
publisher_id = "acme-dev"
module_package_version = "1.0.0"
rust_sdk_version = "0.1.0"
target_triple = "wasm32-wasip2"
transport = "wasm_component"
trust_class = "confined_component"
entrypoint = "demo.wasm"
description = "Test module for downgrade refusal"

[[interfaces]]
slot = "tool"
version_range = "^0.1.0"
protocol_range = "^0.1.0"
negotiated_features = []
"#,
        )
        .unwrap();
        run_store_publish_dev(
            &store_v1,
            &key_v1,
            "test-root",
            &manifest_v1,
            &bin_v1,
            Some("wasm32-wasip2"),
            false,
        )
        .unwrap();

        let err = run_store_upgrade(
            "acme/demo-tool",
            &data_dir,
            &store_v1.to_string_lossy(),
            &pub_v1.to_string_lossy(),
            "test-root",
            "user",
            true,
            false,
        )
        .await
        .unwrap_err();
        assert!(
            err.contains("refusing downgrade"),
            "expected R20 downgrade refusal, got: {err}"
        );

        fs::remove_dir_all(&dir).unwrap();
    }
}
