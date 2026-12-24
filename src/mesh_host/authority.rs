//! What a subagent may do: at most what the agent may do that started it.

use oms_contracts::ResourceHandleId;
use oms_kernel::{AuthorityLayers, CapFlags};
use oms_runtime::{RuntimeError, delegate_subagent_layers, delegate_subagent_strict_attenuate};

use crate::tools::readonly_fs_authority_layers;

/// Let the agent with these rights pass a part of them on. Without that it cannot start subagents.
pub(crate) fn may_delegate(layers: &mut AuthorityLayers) {
    for layer in [&mut layers.user, &mut layers.module, &mut layers.session] {
        layer.flags.delegate = true;
    }
}

/// The rights of a subagent of the agent with the rights `parent`.
///
/// It gets the same ones. Unless it `passes_on` rights itself, it loses the right to do so, which
/// makes them strictly less.
pub(super) fn for_subagent(
    parent: &AuthorityLayers,
    passes_on: bool,
) -> Result<AuthorityLayers, RuntimeError> {
    let own = parent.effective();
    let requested = if passes_on {
        own
    } else {
        let mut only_delegation = CapFlags::empty();
        only_delegation.delegate = true;
        delegate_subagent_strict_attenuate(&own, &only_delegation)?
    };
    delegate_subagent_layers(parent, &requested)
}

/// The rights of a subagent that a member of another node has started here: it can read the
/// workspace, as far as the main agent can.
pub(super) fn for_guest(
    main: &AuthorityLayers,
    _workspace: &ResourceHandleId,
) -> Result<AuthorityLayers, RuntimeError> {
    let read_only = readonly_fs_authority_layers(true).effective();
    delegate_subagent_layers(main, &main.effective().intersect(&read_only))
}

#[cfg(test)]
mod tests {
    use oms_kernel::{CapabilitySet, ResourceScope};

    use super::*;
    use crate::{config::ToolPackPreset, tools::build_authority_layers};

    fn workspace() -> ResourceHandleId {
        ResourceHandleId::new("workspace").unwrap()
    }

    /// The rights of a main agent with this pack.
    fn main_agent(pack: &str) -> AuthorityLayers {
        let preset = ToolPackPreset::parse(pack);
        let mut layers = build_authority_layers(&workspace(), &preset, true);
        may_delegate(&mut layers);
        layers
    }

    #[test]
    fn no_subagent_gets_more_than_its_parent_on_any_level() {
        for pack in ["none", "safe", "files,edit", "standard", "full"] {
            let main = main_agent(pack);
            let leads = for_subagent(&main, true).unwrap();
            let below = for_subagent(&leads, false).unwrap();
            let guest = for_guest(&main, &workspace()).unwrap();
            for (name, child, parent) in [
                ("leads", &leads, &main),
                ("below", &below, &leads),
                ("guest", &guest, &main),
            ] {
                let (child, parent) = (child.effective(), parent.effective());
                assert!(child.subset_of(&parent), "{pack} {name}");
            }
            assert!(
                below.effective().strict_subset_of(&leads.effective()),
                "{pack}"
            );
            // Whoever may not pass rights on cannot start anybody.
            for child in [&below, &guest] {
                assert!(for_subagent(child, false).is_err(), "{pack}");
            }
        }
    }

    #[test]
    fn a_guest_can_only_read_the_workspace() {
        use oms_contracts::{CapabilitySpec, FsConstraints, RelativeResourcePath};
        use oms_runtime::capability_set_from_spec;

        for pack in ["standard", "full"] {
            let guest = for_guest(&main_agent(pack), &workspace()).unwrap();
            let rights = guest.effective();
            let mut only_read = CapFlags::empty();
            only_read.fs_read = true;
            assert_eq!(rights.flags.to_bitmask(), only_read.to_bitmask(), "{pack}");
            assert_eq!(rights.resource_scope, ResourceScope::Any);
            assert!(matches!(rights.secret_scope, ResourceScope::Empty));

            let concrete_read = capability_set_from_spec(&CapabilitySpec::FsRead {
                root_handle: workspace(),
                subpath: Some(RelativeResourcePath::parse("notes.txt").unwrap()),
                constraints: FsConstraints::default(),
            });
            assert!(
                oms_kernel::admit_capability(&guest, &concrete_read).is_ok(),
                "guest must be allowed to read concrete workspace subpaths ({pack})"
            );
            let concrete_write = capability_set_from_spec(&CapabilitySpec::FsWrite {
                root_handle: workspace(),
                subpath: Some(RelativeResourcePath::parse("notes.txt").unwrap()),
                max_write_bytes: Some(64),
            });
            assert!(
                oms_kernel::admit_capability(&guest, &concrete_write).is_err(),
                "guest must never be allowed to write workspace files ({pack})"
            );
        }
        // The main agent of a folder that is protected cannot share what it does not have.
        let preset = ToolPackPreset::Custom(vec!["ssh".to_owned()]);
        let mut main = build_authority_layers(&workspace(), &preset, false);
        may_delegate(&mut main);
        let guest = for_guest(&main, &workspace()).unwrap().effective();
        assert_eq!(guest.flags.to_bitmask(), CapFlags::empty().to_bitmask());
        assert!(guest.subset_of(&CapabilitySet::unbounded()));
    }
}
