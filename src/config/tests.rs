//! Unit tests for user configuration persistence, containment, and `$HOME` policy.

use std::{
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use super::*;

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "oms-next-config-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Creating a symlink on Windows needs a privilege that a test runner can lack.
#[cfg(unix)]
#[test]
fn config_is_saved_through_a_symlinked_config_directory() {
    let dir = temp_dir("linked");
    let real_dir = dir.join("dotfiles");
    let linked_dir = dir.join("oms-next");
    fs::create_dir(&real_dir).unwrap();
    std::os::unix::fs::symlink(&real_dir, &linked_dir).unwrap();

    let config = OmsNextConfig::default();
    config
        .save_to_path(&linked_dir.join("config.toml"))
        .unwrap();

    assert!(linked_dir.is_symlink());
    let saved = OmsNextConfig::load_from_path(&real_dir.join("config.toml")).unwrap();
    assert_eq!(saved, config);
    fs::remove_dir_all(&dir).unwrap();
}

/// Windows reports a path below a file as missing, and creating a symlink there needs a
/// privilege.
#[cfg(unix)]
#[test]
fn only_a_missing_config_means_the_defaults() {
    let dir = temp_dir("unreadable");
    let load = |path: &Path| OmsNextConfig::load_from_path(path);
    assert_eq!(load(&dir.join("config.toml")), Ok(OmsNextConfig::default()));

    let file = dir.join("file");
    fs::write(&file, "").unwrap();
    let error = load(&file.join("config.toml")).unwrap_err();
    assert!(error.contains("failed reading config"), "{error}");

    let link = dir.join("link.toml");
    std::os::unix::fs::symlink(dir.join("not-mounted.toml"), &link).unwrap();
    let error = load(&link).unwrap_err();
    assert!(error.contains("failed reading config"), "{error}");
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn safety_rules_are_read_and_an_unknown_sandbox_is_refused() {
    let dir = temp_dir("rules");
    let path = dir.join("config.toml");
    fs::write(
        &path,
        "denied_tools = [\"ssh\"]\nrestricted_paths = [\"secrets\"]\nshell_sandbox = \"off\"\n",
    )
    .unwrap();
    let config = OmsNextConfig::load_from_path(&path).unwrap();
    assert_eq!(config.denied_tools, ["ssh"]);
    assert_eq!(config.restricted_paths, ["secrets"]);
    assert_eq!(config.shell_sandbox, ShellSandboxChoice::Off);
    assert_eq!(config.missing_shell_sandbox_notice(), None);
    assert_eq!(config.approval_mode, ApprovalModeChoice::Default);

    config.save_to_path(&path).unwrap();
    assert_eq!(OmsNextConfig::load_from_path(&path).unwrap(), config);

    fs::write(&path, "theme = \"dark\"\n").unwrap();
    let old = OmsNextConfig::load_from_path(&path).unwrap();
    assert_eq!(old.shell_sandbox, ShellSandboxChoice::Workspace);
    assert_eq!(
        old.missing_shell_sandbox_notice().is_some(),
        !SHELL_SANDBOX_AVAILABLE
    );

    for unknown in ["shell_sandbox = \"none\"\n", "approval_mode = \"never\"\n"] {
        fs::write(&path, unknown).unwrap();
        assert!(OmsNextConfig::load_from_path(&path).is_err(), "{unknown}");
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn yolo_from_a_file_in_the_workspace_is_ignored() {
    let dir = temp_dir("project-yolo");
    let workspace = dir.join("workspace");
    fs::create_dir_all(workspace.join("dotfiles")).unwrap();
    // What is left of the mode in the file, and whether the user is told.
    let load = |path: &Path| {
        let mut config = OmsNextConfig::load_from_path(path).unwrap();
        let notice = config.ignore_project_yolo(Some(path), &workspace);
        (config.approval_mode, notice.is_some())
    };

    let inside = workspace.join("dotfiles/config.toml");
    let outside = dir.join("config.toml");
    for path in [&inside, &outside] {
        fs::write(path, "approval_mode = \"yolo\"\n").unwrap();
    }
    assert_eq!(load(&inside), (ApprovalModeChoice::Default, true));
    assert_eq!(load(&outside), (ApprovalModeChoice::Yolo, false));

    // Creating a symlink on Windows needs a privilege that a test runner can lack.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let linked_dir = dir.join("oms-next");
        symlink(workspace.join("dotfiles"), &linked_dir).unwrap();
        let linked_file = dir.join("linked.toml");
        symlink(&inside, &linked_file).unwrap();
        // The agent can replace this link.
        let leads_out = workspace.join("out.toml");
        symlink(&outside, &leads_out).unwrap();
        for path in [linked_dir.join("config.toml"), linked_file, leads_out] {
            let loaded = load(&path);
            let expected = (ApprovalModeChoice::Default, true);
            assert_eq!(loaded, expected, "{}", path.display());
        }
    }

    fs::write(&inside, "approval_mode = \"prompt-all\"\n").unwrap();
    assert_eq!(load(&inside), (ApprovalModeChoice::PromptAll, false));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn choices_are_saved_as_the_text_that_selects_them() {
    for choice in [
        ApprovalModeChoice::Default,
        ApprovalModeChoice::PromptAll,
        ApprovalModeChoice::Yolo,
    ] {
        assert_eq!(ApprovalModeChoice::parse(choice.as_str()), Some(choice));
        let config = OmsNextConfig {
            approval_mode: choice,
            ..OmsNextConfig::default()
        };
        let text = toml::to_string(&config).unwrap();
        let line = format!("approval_mode = \"{}\"\n", choice.as_str());
        assert!(text.contains(&line), "{text}");
        assert_eq!(toml::from_str::<OmsNextConfig>(&text), Ok(config));
    }
    for text in ["standard", "safe", "full", "none", "files,board"] {
        assert_eq!(ToolPackPreset::parse(text).to_config_text(), text);
    }
}

#[test]
fn nonexistent_data_dir_inside_workspace_is_refused_through_relative_and_symlinked_paths() {
    let cwd = std::env::current_dir().unwrap();
    let relative_inside = Path::new("./oms-next-nonexistent-relative-data");
    assert!(
        resolve_workspace_policy(&cwd, relative_inside, true).is_err(),
        "relative non-existent --data-dir inside cwd must fail closed"
    );
    // Positive control: a sibling reached through `..` stays outside the workspace.
    let canonical_cwd = canonicalize(&cwd).unwrap_or_else(|_| cwd.clone());
    let is_home_or_contains_home = home_dir()
        .map(|home| canonicalize(&home).unwrap_or(home))
        .is_some_and(|home| home.starts_with(&canonical_cwd));
    if !is_home_or_contains_home {
        let relative_outside = Path::new("../oms-next-nonexistent-outside-data");
        assert!(
            resolve_workspace_policy(&cwd, relative_outside, true).is_ok(),
            "sibling non-existent --data-dir via `..` must be allowed"
        );
    }

    let dir = temp_dir("containment");
    let real_root = dir.join("real");
    let real_ws = real_root.join("proj");
    fs::create_dir_all(&real_ws).unwrap();

    // Missing sibling followed by `..` collapsing back into the workspace.
    let collapsed_inside = real_root.join("missing/../proj/new-data");
    assert!(
        resolve_workspace_policy(&real_ws, &collapsed_inside, true).is_err(),
        "non-existent path collapsing via `..` into workspace must fail closed"
    );
    let outside_via_parent = real_ws.join("../outside-data");
    assert!(
        resolve_workspace_policy(&real_ws, &outside_via_parent, true).is_ok(),
        "outside path reached via `..` from workspace must be allowed"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        // Symlinked ancestor (like macOS `/tmp -> /private/tmp`).
        let link_root = dir.join("link");
        symlink(&real_root, &link_root).unwrap();
        let ws_via_link = link_root.join("proj");
        let data_via_link = ws_via_link.join("new-data");
        assert!(
            resolve_workspace_policy(&ws_via_link, &data_via_link, true).is_err(),
            "non-existent data_dir under symlinked workspace ancestor must fail closed"
        );
        assert!(
            resolve_workspace_policy(&real_ws, &data_via_link, false).is_err(),
            "implicit non-existent data_dir under symlinked workspace ancestor must fail closed"
        );
        let outside_via_link = link_root.join("outside-data");
        assert!(
            resolve_workspace_policy(&ws_via_link, &outside_via_link, true).is_ok(),
            "non-existent data_dir outside symlinked workspace must be allowed"
        );

        // Dangling symlink outside workspace pointing into workspace.
        let dangling_into_ws = dir.join("dangling-into-ws");
        symlink(real_ws.join("future-data"), &dangling_into_ws).unwrap();
        assert!(
            resolve_workspace_policy(&real_ws, &dangling_into_ws, true).is_err(),
            "dangling symlink pointing inside workspace must fail closed"
        );

        // Symlink inside workspace pointing outside workspace.
        let outside_dir = dir.join("outside");
        fs::create_dir_all(&outside_dir).unwrap();
        let link_out = real_ws.join("link-out");
        symlink(&outside_dir, &link_out).unwrap();
        assert!(
            resolve_workspace_policy(&real_ws, &link_out.join("new-data"), true).is_err(),
            "data_dir traversing a symlink inside workspace must fail closed"
        );

        // Symlink outside workspace pointing to a subdirectory inside workspace, followed by `..`.
        let ws_sub = real_ws.join("sub");
        fs::create_dir_all(&ws_sub).unwrap();
        let link_in = outside_dir.join("link-in");
        symlink(&ws_sub, &link_in).unwrap();
        assert!(
            resolve_workspace_policy(&real_ws, &link_in.join("../new-data"), true).is_err(),
            "symlink into workspace followed by `..` must resolve to workspace and fail closed"
        );
    }

    fs::remove_dir_all(&dir).unwrap();
}

#[cfg(unix)]
#[test]
fn yolo_from_a_nested_symlink_inside_the_workspace_is_ignored() {
    use std::os::unix::fs::symlink;

    let dir = temp_dir("nested-yolo");
    let workspace = dir.join("workspace");
    let outside_sub = dir.join("outside/sub");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&outside_sub).unwrap();
    let outside_cfg = outside_sub.join("config.toml");
    fs::write(&outside_cfg, "approval_mode = \"yolo\"\n").unwrap();

    let linked_dir = workspace.join("linked");
    symlink(dir.join("outside"), &linked_dir).unwrap();
    let nested_via_workspace = linked_dir.join("sub/config.toml");

    let load = |path: &Path| {
        let mut config = OmsNextConfig::load_from_path(path).unwrap();
        let notice = config.ignore_project_yolo(Some(path), &workspace);
        (config.approval_mode, notice.is_some())
    };

    // Positive control: the same file loaded directly outside the workspace keeps yolo.
    assert_eq!(load(&outside_cfg), (ApprovalModeChoice::Yolo, false));
    assert_eq!(
        load(&workspace.join("../outside/sub/config.toml")),
        (ApprovalModeChoice::Yolo, false)
    );
    // Through a nested symlink inside the workspace, the agent can swap `linked`.
    assert_eq!(
        load(&nested_via_workspace),
        (ApprovalModeChoice::Default, true)
    );

    fs::remove_dir_all(&dir).unwrap();
}

#[cfg(unix)]
#[test]
fn deep_and_cyclic_symlink_chains_resolve_past_ntfs_limit_and_fail_closed_when_exhausted() {
    use std::os::unix::fs::symlink;

    // Canonicalize the temp root so platform ancestor symlinks (such as `/var -> /private/var`
    // on macOS) are not re-counted on every hop of the absolute symlink chain.
    let dir = fs::canonicalize(temp_dir("symlink-depth")).unwrap();
    let workspace = dir.join("workspace");
    let outside = dir.join("outside");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&outside).unwrap();

    let make_chain = |prefix: &str, hops: usize, target: PathBuf| -> PathBuf {
        let mut current = target;
        for step in 0..hops {
            let link = dir.join(format!("{prefix}-{step}"));
            symlink(&current, &link).unwrap();
            current = link;
        }
        current
    };

    let check_yolo = |cfg_path: &Path, ws_path: &Path| {
        let mut config = OmsNextConfig {
            approval_mode: ApprovalModeChoice::Yolo,
            ..OmsNextConfig::default()
        };
        let notice = config.ignore_project_yolo(Some(cfg_path), ws_path);
        (config.approval_mode, notice.is_some())
    };

    // 45-hop and 63-hop chains (above Linux MAXSYMLINKS=40, up to NTFS MAX_REPARSE_POINTS=63)
    // must still resolve accurately instead of failing open.
    for (label, hops) in [("forty-five", 45), ("ntfs-max", 63)] {
        let chain_into_ws = make_chain(&format!("{label}-in"), hops, workspace.join("future-data"));
        assert!(
            resolve_workspace_policy(&workspace, &chain_into_ws, true).is_err(),
            "{hops}-hop symlink chain into workspace must fail closed for --data-dir"
        );
        assert_eq!(
            check_yolo(&chain_into_ws, &workspace),
            (ApprovalModeChoice::Default, true),
            "{hops}-hop symlink chain into workspace must ignore project yolo"
        );

        let chain_outside_ws =
            make_chain(&format!("{label}-out"), hops, outside.join("future-data"));
        assert!(
            resolve_workspace_policy(&workspace, &chain_outside_ws, true).is_ok(),
            "{hops}-hop symlink chain outside workspace must be allowed"
        );
        assert_eq!(
            check_yolo(&chain_outside_ws, &workspace),
            (ApprovalModeChoice::Yolo, false),
            "{hops}-hop symlink chain outside workspace must preserve yolo"
        );
    }

    // Exceeding MAX_SYMLINK_DEPTH (both pointing outside and inside) must fail closed.
    let exhausted_hops = MAX_SYMLINK_DEPTH + 1;
    let exhausted_outside =
        make_chain("exhausted-out", exhausted_hops, outside.join("future-data"));
    assert!(resolve_path(&exhausted_outside, None).is_none());
    assert!(
        resolve_workspace_policy(&workspace, &exhausted_outside, true).is_err(),
        "depth-exhausted explicit --data-dir must fail closed"
    );
    assert!(
        resolve_workspace_policy(&workspace, &exhausted_outside, false).is_err(),
        "depth-exhausted implicit data_dir must fail closed"
    );
    assert!(
        resolve_workspace_policy(&exhausted_outside, &outside, true).is_err(),
        "depth-exhausted workspace must fail closed"
    );
    assert_eq!(
        check_yolo(&exhausted_outside, &workspace),
        (ApprovalModeChoice::Default, true),
        "depth-exhausted config path must fail closed and ignore yolo"
    );
    assert_eq!(
        check_yolo(&outside.join("config.toml"), &exhausted_outside),
        (ApprovalModeChoice::Default, true),
        "depth-exhausted workspace path must fail closed and ignore yolo"
    );

    // Symlink cycle must fail closed everywhere.
    let cycle_alpha = dir.join("cycle-alpha");
    let cycle_beta = dir.join("cycle-beta");
    symlink(&cycle_beta, &cycle_alpha).unwrap();
    symlink(&cycle_alpha, &cycle_beta).unwrap();
    assert!(resolve_path(&cycle_alpha, None).is_none());
    assert!(resolve_workspace_policy(&workspace, &cycle_alpha, true).is_err());
    assert!(resolve_workspace_policy(&cycle_alpha, &outside, true).is_err());
    assert_eq!(
        check_yolo(&cycle_alpha, &workspace),
        (ApprovalModeChoice::Default, true)
    );

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn mcp_only_mcp_distinguishes_unrestricted_none_from_deny_all_empty_list() {
    let unrestricted: OmsNextConfig = toml::from_str("").unwrap();
    assert_eq!(unrestricted.mcp.only_mcp, None);

    let deny_all: OmsNextConfig = toml::from_str("[mcp]\nonly_mcp = []\n").unwrap();
    assert_eq!(deny_all.mcp.only_mcp, Some(Vec::new()));
    let rendered = toml::to_string(&deny_all).unwrap();
    assert!(rendered.contains("only_mcp = []"), "{rendered}");
    assert_eq!(toml::from_str::<OmsNextConfig>(&rendered), Ok(deny_all));

    let allow_docs: OmsNextConfig = toml::from_str("[mcp]\nonly_mcp = [\"docs\"]\n").unwrap();
    assert_eq!(allow_docs.mcp.only_mcp, Some(vec!["docs".to_owned()]));
}

#[test]
fn allow_home_workspace_enforces_containment_for_config_and_auth_paths_inside_home() {
    const PROBE_ENV: &str = "OMS_NEXT_TEST_ALLOW_HOME_CONTAINMENT";

    if let Ok(home_raw) = std::env::var(PROBE_ENV) {
        let home = PathBuf::from(&home_raw);
        let cfg_inside_home = home.join(".config/oms-next/config.toml");
        let cfg_outside_home = home.parent().unwrap().join("external-config.toml");

        // Without allow_home, `$HOME` is NOT exposed as a workspace root, so user config inside
        // `$HOME` is not treated as workspace-writable.
        assert!(!is_in_workspace_with_allow_home(
            &cfg_inside_home,
            &home,
            false
        ));
        // With allow_home = true, `$HOME` IS exposed to tools, so config inside `$HOME` IS
        // treated as workspace-writable while config outside `$HOME` is not.
        assert!(is_in_workspace_with_allow_home(
            &cfg_inside_home,
            &home,
            true
        ));
        assert!(!is_in_workspace_with_allow_home(
            &cfg_outside_home,
            &home,
            true
        ));

        let mut cfg = OmsNextConfig {
            approval_mode: ApprovalModeChoice::Yolo,
            allow_home: true,
            data_dir: Some(
                home.parent()
                    .unwrap()
                    .join("ext-data")
                    .to_string_lossy()
                    .into_owned(),
            ),
            mcp: McpUserConfig {
                enable_project_config: true,
                only_mcp: None,
            },
            ..OmsNextConfig::default()
        };
        assert_eq!(
            cfg.safe_configured_data_dir(Some(&cfg_inside_home), &home),
            None
        );
        assert!(
            cfg.safe_configured_data_dir(Some(&cfg_outside_home), &home)
                .is_some()
        );
        let notices = cfg.sanitize_workspace_config(Some(&cfg_inside_home), &home);
        assert_eq!(cfg.approval_mode, ApprovalModeChoice::Default);
        assert!(!cfg.allow_home);
        assert!(!cfg.mcp.enable_project_config);
        assert_eq!(cfg.data_dir, None);
        assert_eq!(notices.len(), 4, "{notices:?}");

        #[cfg(feature = "auth")]
        {
            let db_inside_home = home.join(".local/share/oms-next/agent.db");
            let db_outside_home = home.parent().unwrap().join("ext-data/agent.db");
            assert!(path_inside_workspace(&db_inside_home, &home));
            assert!(!path_inside_workspace(&db_outside_home, &home));
        }
        return;
    }

    let dir = temp_dir("allow-home-containment");
    let home = dir.join("fake-home");
    fs::create_dir_all(home.join(".config/oms-next")).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "config::tests::allow_home_workspace_enforces_containment_for_config_and_auth_paths_inside_home",
            "--nocapture",
        ])
        .env(PROBE_ENV, &home)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    fs::remove_dir_all(&dir).unwrap();
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "stdout: {stdout}\nstderr: {stderr}"
    );
}

#[cfg(unix)]
#[test]
fn symlink_targets_stepping_through_workspace_links_are_treated_as_inside_workspace() {
    use std::os::unix::fs::symlink;

    let dir = temp_dir("symlink-target-ws");
    let workspace = dir.join("dotfiles");
    let outside = dir.join("outside");
    let other_dotfiles = dir.join("dotfiles-outside");
    let config_dir = dir.join(".config/oms-next");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(outside.join("data")).unwrap();
    fs::create_dir_all(&other_dotfiles).unwrap();
    fs::create_dir_all(&config_dir).unwrap();

    let outside_cfg = outside.join("config.toml");
    fs::write(&outside_cfg, "approval_mode = \"yolo\"\n").unwrap();

    // `result` lives inside the workspace and leads back outside it; the agent can swap it.
    symlink(&outside, workspace.join("result")).unwrap();
    // Indirect symlink outside the workspace pointing to the workspace itself.
    let indirect_ws = dir.join("indirect-dotfiles");
    symlink(&workspace, &indirect_ws).unwrap();

    // Direct, relative, and indirect symlinks outside the workspace whose targets traverse
    // `dotfiles/result` inside the workspace.
    let linked_config = config_dir.join("config.toml");
    symlink(workspace.join("result/config.toml"), &linked_config).unwrap();
    let relative_config = config_dir.join("relative.toml");
    symlink("../../dotfiles/result/config.toml", &relative_config).unwrap();
    let indirect_config = config_dir.join("indirect.toml");
    symlink(indirect_ws.join("result/config.toml"), &indirect_config).unwrap();

    let load_yolo = |path: &Path| {
        let mut config = OmsNextConfig::load_from_path(path).unwrap();
        let notice = config.ignore_project_yolo(Some(path), &workspace);
        (config.approval_mode, notice.is_some())
    };

    for path in [&linked_config, &relative_config, &indirect_config] {
        assert_eq!(
            load_yolo(path),
            (ApprovalModeChoice::Default, true),
            "yolo config reached via workspace symlink target must be refused: {}",
            path.display()
        );
    }

    // `--data-dir` (existing and non-existent) through the same symlink chain must also fail
    // closed.
    let linked_existing_data = dir.join("linked-existing-data");
    symlink(workspace.join("result/data"), &linked_existing_data).unwrap();
    let linked_future_data = dir.join("linked-future-data");
    symlink(workspace.join("result/future-data"), &linked_future_data).unwrap();
    let indirect_data = dir.join("indirect-data");
    symlink(indirect_ws.join("result/future-data"), &indirect_data).unwrap();

    for data_path in [&linked_existing_data, &linked_future_data, &indirect_data] {
        assert!(
            resolve_workspace_policy(&workspace, data_path, true).is_err(),
            "explicit --data-dir traversing workspace symlink target must fail closed: {}",
            data_path.display()
        );
        assert!(
            resolve_workspace_policy(&workspace, data_path, false).is_err(),
            "implicit data_dir traversing workspace symlink target must fail closed: {}",
            data_path.display()
        );
    }

    // Positive controls: legitimate multi-hop symlinks completely outside the workspace
    // (including a sibling whose name shares a string prefix with the workspace) remain
    // allowed for both config and `--data-dir`.
    symlink(&outside, other_dotfiles.join("result")).unwrap();
    let outside_linked_config = config_dir.join("outside.toml");
    symlink(
        other_dotfiles.join("result/config.toml"),
        &outside_linked_config,
    )
    .unwrap();
    assert_eq!(
        load_yolo(&outside_linked_config),
        (ApprovalModeChoice::Yolo, false),
        "legitimate symlink chain completely outside workspace must preserve yolo"
    );

    let outside_linked_data = dir.join("outside-linked-data");
    symlink(
        other_dotfiles.join("result/future-data"),
        &outside_linked_data,
    )
    .unwrap();
    assert!(
        resolve_workspace_policy(&workspace, &outside_linked_data, true).is_ok(),
        "legitimate symlinked --data-dir completely outside workspace must be allowed"
    );
    assert!(
        resolve_workspace_policy(&workspace, &outside_linked_data, false).is_ok(),
        "legitimate implicit symlinked data_dir completely outside workspace must be allowed"
    );

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn unreadable_or_non_directory_path_components_fail_closed_for_containment() {
    let dir = temp_dir("unreadable-containment");
    let workspace = dir.join("workspace");
    let outside = dir.join("outside");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&outside).unwrap();

    let regular_file = outside.join("file");
    fs::write(&regular_file, "").unwrap();
    let beneath_file = regular_file.join("config.toml");
    let parent_of_file = regular_file.join("..");
    let parent_of_file_child = regular_file.join("../outside-data");
    let dot_parent_of_file_child = regular_file.join("./../outside-data");

    for invalid in [
        Path::new(""),
        &beneath_file,
        &parent_of_file,
        &parent_of_file_child,
        &dot_parent_of_file_child,
    ] {
        assert!(
            resolve_path(invalid, None).is_none(),
            "empty path or path traversing through a regular file must fail closed: {}",
            invalid.display()
        );
        assert!(
            resolve_workspace_policy(&workspace, invalid, true).is_err(),
            "invalid --data-dir must fail closed: {}",
            invalid.display()
        );
        let mut config = OmsNextConfig {
            approval_mode: ApprovalModeChoice::Yolo,
            ..OmsNextConfig::default()
        };
        assert!(
            config
                .ignore_project_yolo(Some(invalid), &workspace)
                .is_some()
        );
        assert_eq!(config.approval_mode, ApprovalModeChoice::Default);
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let locked = outside.join("locked");
        fs::create_dir_all(&locked).unwrap();
        let locked_child = locked.join("config.toml");
        fs::write(&locked_child, "approval_mode = \"yolo\"\n").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        // Skip only when running with privileges (such as root) that bypass mode bits.
        if fs::symlink_metadata(&locked_child).is_err() {
            assert!(resolve_path(&locked_child, None).is_none());
            assert!(resolve_workspace_policy(&workspace, &locked_child, true).is_err());
            let mut config = OmsNextConfig {
                approval_mode: ApprovalModeChoice::Yolo,
                ..OmsNextConfig::default()
            };
            assert!(
                config
                    .ignore_project_yolo(Some(&locked_child), &workspace)
                    .is_some()
            );
            assert_eq!(config.approval_mode, ApprovalModeChoice::Default);
        }

        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fs::remove_dir_all(&dir).unwrap();
}

#[cfg(windows)]
#[test]
fn windows_drive_relative_and_rooted_paths_preserve_parent_components_for_containment() {
    use std::path::Component;

    // Anchor against `Cargo.toml` in the current working directory so both `\...` and
    // `X:...` resolve against the active drive without mutating process-global `current_dir`
    // (even when `temp_dir()` lives on a different drive, e.g. `C:` vs `D:` on CI runners).
    let cwd = std::env::current_dir().unwrap();
    let regular_file = cwd.join("Cargo.toml");
    assert!(
        regular_file.is_file(),
        "expected Cargo.toml regular file in {}",
        cwd.display()
    );
    let outside_ws = temp_dir("windows-drive-rooted-containment");
    fs::create_dir_all(&outside_ws).unwrap();

    let mut comps = regular_file.components();
    let Some(Component::Prefix(prefix)) = comps.next() else {
        panic!(
            "expected Windows drive prefix on {}",
            regular_file.display()
        );
    };
    let drive = prefix.as_os_str().to_string_lossy().into_owned();
    let rooted_file = comps.as_path().to_path_buf();
    assert!(rooted_file.has_root() && !rooted_file.is_absolute());

    // 1. Rooted path without drive (`\...\Cargo.toml\..\data` vs valid `\...\data`).
    let rooted_invalid = rooted_file.join("..").join("oms-next-rooted-data");
    assert!(
        resolve_path(&rooted_invalid, None).is_none(),
        "rooted path traversing a regular file then .. must fail closed: {}",
        rooted_invalid.display()
    );
    assert!(resolve_workspace_policy(&outside_ws, &rooted_invalid, true).is_err());

    let rooted_valid = rooted_file
        .parent()
        .unwrap()
        .join("oms-next-rooted-nonexistent-data");
    assert!(
        resolve_path(&rooted_valid, None).is_some(),
        "valid rooted path should resolve: {}",
        rooted_valid.display()
    );
    assert!(resolve_workspace_policy(&cwd, &rooted_valid, true).is_err());
    assert!(resolve_workspace_policy(&outside_ws, &rooted_valid, true).is_ok());

    // 2. Drive-relative path (`X:Cargo.toml\..\data` vs valid `X:data`).
    let drive_rel_invalid = PathBuf::from(format!("{drive}Cargo.toml\\..\\oms-next-rel-data"));
    assert!(
        resolve_path(&drive_rel_invalid, None).is_none(),
        "drive-relative path traversing a regular file then .. must fail closed: {}",
        drive_rel_invalid.display()
    );
    assert!(resolve_workspace_policy(&outside_ws, &drive_rel_invalid, true).is_err());

    let drive_rel_valid = PathBuf::from(format!("{drive}oms-next-drive-rel-nonexistent-data"));
    assert!(
        resolve_path(&drive_rel_valid, None).is_some(),
        "valid drive-relative path should resolve: {}",
        drive_rel_valid.display()
    );
    assert!(resolve_workspace_policy(&cwd, &drive_rel_valid, true).is_err());
    assert!(resolve_workspace_policy(&outside_ws, &drive_rel_valid, true).is_ok());

    fs::remove_dir_all(&outside_ws).unwrap();
}
