//! The rights that the tools of a session can get at most.

use oms_contracts::ResourceHandleId;
use oms_kernel::{AuthorityLayers, CapFlags, CapabilitySet, ResourceScope};
use oms_runtime::{canonical_resource_id, readonly_workspace_authority_layers};

use super::normalize_tool_pack_name;
use crate::config::ToolPackPreset;

/// Build Verus-verified 6-layer [`AuthorityLayers`] matching `preset` and workspace exposure,
/// while preserving `ApprovalPolicyConfig` interactive approval gating for mutating/exec tools.
pub(crate) fn build_authority_layers(
    ws_handle: &ResourceHandleId,
    preset: &ToolPackPreset,
    expose_workspace_root: bool,
) -> AuthorityLayers {
    match preset {
        ToolPackPreset::Safe | ToolPackPreset::None => {
            readonly_workspace_authority_layers(ws_handle)
        }
        ToolPackPreset::Standard => {
            if !expose_workspace_root {
                return readonly_workspace_authority_layers(ws_handle);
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
                    Some("edit") => {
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
                    Some("browser" | "mcp") => {
                        only_files = false;
                        only_workspace_fs = false;
                        flags.process_spawn = true;
                        flags.network_connect = true;
                        needs_any_resource = true;
                    }
                    Some("desktop") => {
                        only_files = false;
                        only_workspace_fs = false;
                        flags.process_spawn = true;
                        flags.artifact_read = true;
                        needs_any_resource = true;
                    }
                    _ => {
                        only_files = false;
                        only_workspace_fs = false;
                    }
                }
            }

            if only_files {
                return readonly_workspace_authority_layers(ws_handle);
            }

            let cap = CapabilitySet {
                flags,
                resource_scope: if needs_any_resource {
                    ResourceScope::Any
                } else if only_workspace_fs && expose_workspace_root {
                    ResourceScope::Single(canonical_resource_id(ws_handle.as_str(), ""))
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
        assert_eq!(
            eff.resource_scope,
            ResourceScope::Single(canonical_resource_id("workspace", ""))
        );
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
}
