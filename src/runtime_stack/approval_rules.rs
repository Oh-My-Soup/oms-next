//! Turns `denied_tools` and `restricted_paths` of the user config into the approval policy.

use std::{
    iter,
    path::{Component, Path, PathBuf, is_separator},
};

use oms_platform_user::{canonicalize, home_dir};
use oms_runtime::ApprovalPolicyConfig;

use crate::{
    config::{ApprovalModeChoice, OmsNextConfig},
    tools::BUILT_IN_TOOL_IDS,
};

/// The approval policy of a session in `workspace`.
///
/// The runtime refuses a denied tool in every mode. For a restricted path it always asks, also in
/// the mode `yolo`.
pub(super) fn approval_policy(
    cfg: &OmsNextConfig,
    workspace: &Path,
    mode: ApprovalModeChoice,
) -> ApprovalPolicyConfig {
    let home = home_dir();
    ApprovalPolicyConfig {
        mode: mode.policy_mode(),
        user_denied_tools: all_denied_names(cfg).map(str::to_owned).collect(),
        restricted_paths: cfg
            .restricted_paths
            .iter()
            .map(|entry| entry.trim())
            .filter(|entry| !entry.is_empty())
            .flat_map(|entry| restricted_path_forms(entry, workspace, home.as_deref()))
            .collect(),
        workspace_root: Some(real_path(workspace)).filter(|root| root.is_absolute()),
        ..ApprovalPolicyConfig::default()
    }
}

fn denied_tools(cfg: &OmsNextConfig) -> impl Iterator<Item = &str> {
    cfg.denied_tools
        .iter()
        .map(|name| name.trim())
        .filter(|name| !name.is_empty())
}

/// `name`, and the other name of the same tool if it has two. Whoever denies one means the tool.
fn all_names(name: &str) -> impl Iterator<Item = &str> {
    let other = match name {
        "mesh" => Some("swarm"),
        "swarm" => Some("mesh"),
        _ => None,
    };
    iter::once(name).chain(other)
}

/// Every name that the config denies, as the runtime compares it.
fn all_denied_names(cfg: &OmsNextConfig) -> impl Iterator<Item = &str> {
    denied_tools(cfg).flat_map(all_names)
}

/// Whether the config denies the tool `name`.
#[cfg(any(
    feature = "mesh",
    all(feature = "middleware-core", feature = "tool-lsp")
))]
pub(crate) fn is_denied_tool(cfg: &OmsNextConfig, name: &str) -> bool {
    all_denied_names(cfg).any(|denied| denied == name)
}

/// A notice for every denied name that no tool has, because such a rule protects nothing.
pub(super) fn unknown_denied_tools(cfg: &OmsNextConfig, loaded_tool_ids: &[String]) -> Vec<String> {
    denied_tools(cfg)
        .filter(|name| {
            !BUILT_IN_TOOL_IDS.contains(name) && !loaded_tool_ids.iter().any(|loaded| loaded == name)
        })
        .map(|name| {
            format!(
                "`denied_tools` in the config names `{name}`, but there is no tool with that name. Tool names are listed by `/tools`, for example `read_file` or `shell`."
            )
        })
        .collect()
}

/// `path` without symlinks, or as it is if it cannot be resolved.
fn real_path(path: &Path) -> PathBuf {
    canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The spellings of a config entry that a call can use.
///
/// The runtime knows only the real path of the workspace and does not follow symlinks.
fn restricted_path_forms(entry: &str, workspace: &Path, home: Option<&Path>) -> Vec<String> {
    let path = match (entry.strip_prefix('~'), home) {
        (Some(""), Some(home)) => home.to_path_buf(),
        (Some(rest), Some(home)) if rest.starts_with(is_separator) => {
            home.join(rest.trim_start_matches(is_separator))
        }
        _ => PathBuf::from(entry),
    };
    // The runtime restricts every path if an entry contains `..`, so keep it as it is.
    if path.components().any(|part| part == Component::ParentDir) {
        return vec![entry.to_owned()];
    }

    let real_workspace = real_path(workspace);
    let mut forms = Vec::new();
    if path.is_absolute() {
        for candidate in [&path, &real_path(&path)] {
            push_form(&mut forms, candidate);
            for root in [workspace, real_workspace.as_path()] {
                if let Ok(inside) = candidate.strip_prefix(root) {
                    push_form(&mut forms, inside);
                }
            }
        }
    } else {
        let clean: PathBuf = path
            .components()
            .filter(|part| *part != Component::CurDir)
            .collect();
        push_form(&mut forms, &clean);
        push_form(&mut forms, &real_workspace.join(&clean));
        if workspace.is_absolute() {
            push_form(&mut forms, &workspace.join(&clean));
        }
    }
    forms
}

fn push_form(forms: &mut Vec<String>, path: &Path) {
    let text = if path.as_os_str().is_empty() {
        // The workspace itself.
        ".".to_owned()
    } else {
        // The components leave out separators at the end, except for a root folder.
        let clean: PathBuf = path.components().collect();
        clean.to_string_lossy().into_owned()
    };
    if !forms.contains(&text) {
        forms.push(text);
    }
}

#[cfg(test)]
mod tests {
    use oms_kernel::ApprovalMode;

    use super::*;

    fn config(denied_tools: &[&str], restricted_paths: &[&str]) -> OmsNextConfig {
        OmsNextConfig {
            denied_tools: denied_tools.iter().map(|name| (*name).to_owned()).collect(),
            restricted_paths: restricted_paths
                .iter()
                .map(|path| (*path).to_owned())
                .collect(),
            ..OmsNextConfig::default()
        }
    }

    /// A path that is absolute on this system.
    fn absolute(path: &str) -> String {
        if cfg!(windows) {
            format!("C:{}", path.replace('/', "\\"))
        } else {
            path.to_owned()
        }
    }

    #[test]
    fn the_rules_reach_the_policy_in_every_mode() {
        let cfg = config(&[" shell ", ""], &["secrets"]);
        for (choice, mode) in [
            (ApprovalModeChoice::Default, ApprovalMode::Default),
            (ApprovalModeChoice::PromptAll, ApprovalMode::PromptAll),
            (ApprovalModeChoice::Yolo, ApprovalMode::Yolo),
        ] {
            let policy = approval_policy(&cfg, Path::new(&absolute("/no/such/workspace")), choice);
            assert_eq!(
                policy.user_denied_tools.into_iter().collect::<Vec<_>>(),
                ["shell"]
            );
            assert_eq!(policy.mode, mode);
            assert!(policy.restricted_paths.contains(&"secrets".to_owned()));
        }
    }

    #[cfg(feature = "mesh")]
    #[test]
    fn a_tool_is_denied_exactly_when_the_policy_denies_it() {
        let cfg = config(&[" swarm ", "Shell"], &[]);
        let workspace = absolute("/no/such/workspace");
        let policy = approval_policy(&cfg, Path::new(&workspace), ApprovalModeChoice::Default);
        for (name, is_denied) in [("swarm", true), ("mesh", true), ("shell", false)] {
            assert_eq!(is_denied_tool(&cfg, name), is_denied, "{name}");
            assert_eq!(policy.user_denied_tools.contains(name), is_denied, "{name}");
        }
    }

    #[test]
    fn restricted_paths_are_given_relative_to_the_workspace_and_absolute() {
        let workspace = absolute("/no/such/workspace");
        let secrets = absolute("/no/such/workspace/secrets");
        let home = absolute("/no/such");
        let forms =
            |entry: &str| restricted_path_forms(entry, Path::new(&workspace), Some(home.as_ref()));

        assert_eq!(forms("./secrets/"), ["secrets", &secrets]);
        assert_eq!(forms(&secrets), [&secrets, "secrets"]);
        assert_eq!(forms("~/workspace/secrets"), [&secrets, "secrets"]);
        assert_eq!(forms("~/.ssh"), [absolute("/no/such/.ssh")]);
        assert_eq!(forms(&workspace), [&workspace, "."]);
        assert_eq!(forms(&absolute("/")), [absolute("/")]);
        assert_eq!(forms("../other"), ["../other"], "restricts every path");
    }

    #[test]
    fn a_denied_name_without_a_tool_is_reported() {
        let cfg = config(&["files", "shell", "store_tool"], &[]);
        let notices = unknown_denied_tools(&cfg, &["store_tool".to_owned()]);
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains("`files`"), "{notices:?}");
    }
}
