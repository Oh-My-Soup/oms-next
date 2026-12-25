//! The rights that the tools of a session can get at most.

use oms_contracts::ResourceHandleId;
use oms_kernel::{AuthorityLayers, CapFlags, CapabilitySet, ResourceScope};

use super::normalize_tool_pack_name;
use crate::config::ToolPackPreset;

/// Least-privilege read-only filesystem [`AuthorityLayers`] for confined workspace access.
///
/// `oms-tool-files` (`read_file`, `list_dir`, `grep`, `glob`, `tree`) declares concrete per-call
/// `CapabilitySpec::FsRead { root_handle, subpath: Some(rel) }`, which `oms-runtime` hashes via
/// `canonical_resource_id(root_handle, subpath)` into distinct resource IDs. Because `oms-kernel`
/// `ResourceScope` has no prefix tree (`Empty | Single(u64) | Any`), `ResourceScope::Any` is
/// required to admit concrete subpaths under `"workspace"`, while `ConfinedFsCapBroker` strictly
/// confines root handles to the registered `"workspace"` directory (and registers zero roots when
/// `expose_workspace_root == false`).
pub(crate) fn readonly_fs_authority_layers(expose_workspace_root: bool) -> AuthorityLayers {
    let mut flags = CapFlags::empty();
    let resource_scope = if expose_workspace_root {
        flags.fs_read = true;
        ResourceScope::Any
    } else {
        ResourceScope::Empty
    };
    let cap = CapabilitySet {
        flags,
        resource_scope,
        secret_scope: ResourceScope::Empty,
    };
    AuthorityLayers {
        admin: CapabilitySet::unbounded(),
        user: cap,
        module: cap,
        session: cap,
        parent: CapabilitySet::unbounded(),
        invocation: CapabilitySet::unbounded(),
    }
}

/// Build Verus-verified 6-layer [`AuthorityLayers`] matching `preset` and workspace exposure,
/// while preserving `ApprovalPolicyConfig` interactive approval gating for mutating/exec tools.
pub(crate) fn build_authority_layers(
    _ws_handle: &ResourceHandleId,
    preset: &ToolPackPreset,
    expose_workspace_root: bool,
) -> AuthorityLayers {
    match preset {
        ToolPackPreset::Safe | ToolPackPreset::None => {
            readonly_fs_authority_layers(expose_workspace_root)
        }
        ToolPackPreset::Standard => {
            if !expose_workspace_root {
                return readonly_fs_authority_layers(false);
            }
            let mut flags = CapFlags::empty();
            flags.fs_read = true;
            flags.fs_write = true;
            flags.process_spawn = true;
            // For shell calls that ask for the network. The user approves each one.
            flags.network_connect = true;
            flags.session_read = true;
            flags.session_append = true;
            flags.artifact_read = true;
            let cap = CapabilitySet {
                flags,
                resource_scope: ResourceScope::Any,
                secret_scope: ResourceScope::Empty,
            };
            AuthorityLayers {
                admin: CapabilitySet::unbounded(),
                user: cap,
                module: cap,
                session: cap,
                parent: CapabilitySet::unbounded(),
                invocation: CapabilitySet::unbounded(),
            }
        }
        ToolPackPreset::Full => {
            let mut flags = CapFlags::all();
            if !expose_workspace_root {
                flags.fs_read = false;
                flags.fs_write = false;
            }
            let cap = CapabilitySet {
                flags,
                resource_scope: ResourceScope::Any,
                secret_scope: ResourceScope::Any,
            };
            AuthorityLayers {
                admin: CapabilitySet::unbounded(),
                user: cap,
                module: cap,
                session: cap,
                parent: CapabilitySet::unbounded(),
                invocation: CapabilitySet::unbounded(),
            }
        }
        ToolPackPreset::Custom(items) => {
            let mut flags = CapFlags::empty();
            let mut needs_any_resource = false;
            let mut needs_secret_scope = false;
            let mut only_files = !items.is_empty();
            let mut only_workspace_fs = !items.is_empty();

            for raw in items {
                match normalize_tool_pack_name(raw) {
                    Some("files") => {
                        if expose_workspace_root {
                            flags.fs_read = true;
                        }
                    }
                    // Messages need no rights, and subagents get theirs from this agent.
                    Some("mesh") => {}
                    Some("edit" | "ast") => {
                        only_files = false;
                        if expose_workspace_root {
                            flags.fs_read = true;
                            flags.fs_write = true;
                        }
                    }
                    Some("board") => {
                        only_files = false;
                        only_workspace_fs = false;
                        flags.fs_read = true;
                        flags.fs_write = true;
                        flags.session_read = true;
                        flags.session_append = true;
                        needs_any_resource = true;
                    }
                    Some("shell") => {
                        only_files = false;
                        only_workspace_fs = false;
                        if expose_workspace_root {
                            flags.fs_read = true;
                            flags.fs_write = true;
                            flags.process_spawn = true;
                            flags.network_connect = true;
                            needs_any_resource = true;
                        }
                    }
                    Some(pack @ ("lsp" | "dap")) => {
                        only_files = false;
                        only_workspace_fs = false;
                        if expose_workspace_root {
                            flags.fs_read = true;
                            flags.process_spawn = true;
                            // A language server gets part of the rights of the call that starts it.
                            flags.delegate |= pack == "lsp";
                            // For servers and adapters that the user configured without a sandbox.
                            flags.fs_write = true;
                            flags.network_connect = true;
                            needs_any_resource = true;
                        }
                    }
                    Some("re-disasm") => {
                        only_files = false;
                        only_workspace_fs = false;
                        if expose_workspace_root {
                            flags.fs_read = true;
                            flags.fs_write = true;
                            flags.process_spawn = true;
                            flags.artifact_read = true;
                            needs_any_resource = true;
                        }
                    }
                    Some("ssh") => {
                        only_files = false;
                        only_workspace_fs = false;
                        flags.process_spawn = true;
                        flags.network_connect = true;
                        flags.secret_use = true;
                        needs_any_resource = true;
                        needs_secret_scope = true;
                    }
                    Some("a2a") => {
                        only_files = false;
                        only_workspace_fs = false;
                        flags.network_connect = true;
                        needs_any_resource = true;
                    }
                    Some("browser") => {
                        only_files = false;
                        only_workspace_fs = false;
                        flags.process_spawn = true;
                        flags.network_connect = true;
                        needs_any_resource = true;
                    }
                    Some("mcp") => {
                        only_files = false;
                        only_workspace_fs = false;
                        if expose_workspace_root {
                            flags.fs_read = true;
                        }
                        flags.process_spawn = true;
                        flags.network_connect = true;
                        flags.delegate = true;
                        needs_any_resource = true;
                    }
                    Some("web" | "forge") => {
                        only_files = false;
                        only_workspace_fs = false;
                        flags.network_connect = true;
                        flags.secret_use = true;
                        needs_any_resource = true;
                        needs_secret_scope = true;
                    }
                    Some("desktop") => {
                        only_files = false;
                        only_workspace_fs = false;
                        flags.process_spawn = true;
                        flags.artifact_read = true;
                        needs_any_resource = true;
                    }
                    Some("git") => {
                        only_files = false;
                        only_workspace_fs = false;
                        if expose_workspace_root {
                            flags.fs_read = true;
                            flags.fs_write = true;
                            flags.process_spawn = true;
                            needs_any_resource = true;
                        }
                    }
                    Some("docs") => {
                        only_files = false;
                        if expose_workspace_root {
                            flags.fs_read = true;
                            flags.artifact_read = true;
                            needs_any_resource = true;
                        }
                    }
                    Some("eval") => {
                        only_files = false;
                        only_workspace_fs = false;
                        if expose_workspace_root {
                            flags.fs_read = true;
                            flags.process_spawn = true;
                            needs_any_resource = true;
                        }
                    }
                    Some("interact" | "async-jobs") => {
                        only_files = false;
                        only_workspace_fs = false;
                        flags.session_read = true;
                        flags.session_append = true;
                        needs_any_resource = true;
                    }
                    Some("middleware-advanced") => {
                        only_files = false;
                        only_workspace_fs = false;
                        flags.session_read = true;
                        flags.session_append = true;
                        flags.fs_read = true;
                        flags.fs_write = true;
                        needs_any_resource = true;
                    }
                    _ => {
                        only_files = false;
                        only_workspace_fs = false;
                    }
                }
            }

            if only_files {
                return readonly_fs_authority_layers(expose_workspace_root);
            }

            let cap = CapabilitySet {
                flags,
                resource_scope: if needs_any_resource
                    || (only_workspace_fs && expose_workspace_root)
                {
                    ResourceScope::Any
                } else {
                    ResourceScope::Empty
                },
                secret_scope: if needs_secret_scope {
                    ResourceScope::Any
                } else {
                    ResourceScope::Empty
                },
            };
            AuthorityLayers {
                admin: CapabilitySet::unbounded(),
                user: cap,
                module: cap,
                session: cap,
                parent: CapabilitySet::unbounded(),
                invocation: CapabilitySet::unbounded(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use oms_contracts::{CapabilitySpec, FsConstraints, RelativeResourcePath};
    use oms_runtime::capability_set_from_spec;

    use super::*;

    #[test]
    fn custom_files_and_edit_scopes_strictly_to_workspace_without_exec() {
        let ws = ResourceHandleId::new("workspace").unwrap();
        let custom = build_authority_layers(
            &ws,
            &ToolPackPreset::Custom(vec!["files".to_owned(), "edit".to_owned()]),
            true,
        );
        let eff = custom.effective();
        assert!(eff.flags.fs_read);
        assert!(eff.flags.fs_write);
        assert!(!eff.flags.process_spawn);
        assert!(!eff.flags.network_connect);
        assert!(!eff.flags.secret_use);
        assert_eq!(eff.resource_scope, ResourceScope::Any);
        assert_eq!(eff.secret_scope, ResourceScope::Empty);

        let concrete_read = capability_set_from_spec(&CapabilitySpec::FsRead {
            root_handle: ws.clone(),
            subpath: Some(RelativeResourcePath::parse("hello.rs").unwrap()),
            constraints: FsConstraints::default(),
        });
        assert!(
            oms_kernel::admit_capability(&custom, &concrete_read).is_ok(),
            "custom files+edit must admit concrete workspace subpath reads"
        );
        let safe = build_authority_layers(&ws, &ToolPackPreset::Safe, true);
        assert!(oms_kernel::admit_capability(&safe, &concrete_read).is_ok());
        let concrete_write = capability_set_from_spec(&CapabilitySpec::FsWrite {
            root_handle: ws,
            subpath: Some(RelativeResourcePath::parse("hello.rs").unwrap()),
            max_write_bytes: Some(128),
        });
        assert!(oms_kernel::admit_capability(&safe, &concrete_write).is_err());
    }

    #[test]
    fn authority_layers_enforces_least_privilege_for_safe_and_standard() {
        let ws = ResourceHandleId::new("workspace").unwrap();
        let safe = build_authority_layers(&ws, &ToolPackPreset::Safe, true);
        let safe_eff = safe.effective();
        assert!(safe_eff.flags.fs_read);
        assert!(!safe_eff.flags.fs_write);
        assert!(!safe_eff.flags.process_spawn);
        assert!(!safe_eff.flags.network_connect);

        let std_home = build_authority_layers(&ws, &ToolPackPreset::Standard, false);
        assert!(!std_home.effective().flags.process_spawn);
        assert!(!std_home.effective().flags.fs_write);

        let std_proj = build_authority_layers(&ws, &ToolPackPreset::Standard, true);
        let proj_eff = std_proj.effective();
        assert!(proj_eff.flags.fs_read);
        assert!(proj_eff.flags.fs_write);
        assert!(proj_eff.flags.process_spawn);
        assert!(!proj_eff.flags.secret_use);

        // A shell call that asks for the network must reach the approval prompt.
        for preset in [
            ToolPackPreset::Standard,
            ToolPackPreset::Custom(vec!["shell".to_owned()]),
        ] {
            let layers = build_authority_layers(&ws, &preset, true);
            assert!(layers.effective().flags.network_connect, "{preset:?}");
        }
        let disasm = ToolPackPreset::Custom(vec!["re-disasm".to_owned()]);
        let layers = build_authority_layers(&ws, &disasm, true);
        assert!(!layers.effective().flags.network_connect);
    }

    /// What a call of the only enabled tool asks for must be admitted, or nobody can approve it.
    #[test]
    fn a_tool_enabled_on_its_own_may_ask_for_what_its_calls_need() {
        let ws = ResourceHandleId::new("workspace").unwrap();
        for (pack, needs_delegate) in [("lsp", true), ("dap", false)] {
            let preset = ToolPackPreset::Custom(vec![pack.to_owned()]);
            let flags = build_authority_layers(&ws, &preset, true).effective().flags;
            assert!(flags.fs_read && flags.process_spawn, "{pack}");
            assert!(flags.fs_write && flags.network_connect, "{pack}");
            assert_eq!(flags.delegate, needs_delegate, "{pack}");
        }
    }

    #[test]
    fn middleware_advanced_pack_admits_managed_skills_fs_and_session_without_exec_or_network() {
        let ws = ResourceHandleId::new("workspace").unwrap();
        let managed_skills = ResourceHandleId::new("managed_skills").unwrap();
        let preset = ToolPackPreset::Custom(vec!["middleware-advanced".to_owned()]);

        for expose_workspace_root in [true, false] {
            let layers = build_authority_layers(&ws, &preset, expose_workspace_root);
            let eff = layers.effective();
            assert!(eff.flags.session_read);
            assert!(eff.flags.session_append);
            assert!(eff.flags.fs_read);
            assert!(eff.flags.fs_write);
            assert!(!eff.flags.process_spawn);
            assert!(!eff.flags.network_connect);
            assert!(!eff.flags.secret_use);
            assert_eq!(eff.resource_scope, ResourceScope::Any);

            let skill_read = capability_set_from_spec(&CapabilitySpec::FsRead {
                root_handle: managed_skills.clone(),
                subpath: Some(RelativeResourcePath::parse("custom/SKILL.md").unwrap()),
                constraints: FsConstraints::default(),
            });
            let skill_write = capability_set_from_spec(&CapabilitySpec::FsWrite {
                root_handle: managed_skills.clone(),
                subpath: Some(RelativeResourcePath::parse("custom/SKILL.md").unwrap()),
                max_write_bytes: Some(4096),
            });
            assert!(
                oms_kernel::admit_capability(&layers, &skill_read).is_ok(),
                "middleware-advanced must admit managed_skills FsRead"
            );
            assert!(
                oms_kernel::admit_capability(&layers, &skill_write).is_ok(),
                "middleware-advanced must admit managed_skills FsWrite"
            );
        }
    }
}
