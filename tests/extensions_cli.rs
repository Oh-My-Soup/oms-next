//! Integration tests for profiles, completions, usage, and opt-in extension CLI subcommands
//! across both lean default and `--all-features` builds.

#![forbid(unsafe_code)]

use std::process::Command;

fn oms_bin() -> &'static str {
    env!("CARGO_BIN_EXE_oms-next")
}

#[test]
fn completions_and_profile_alias_emit_valid_shell_scripts() {
    for shell in ["bash", "zsh", "fish", "powershell"] {
        let out = Command::new(oms_bin())
            .args(["completions", shell])
            .output()
            .expect("completions command should execute");
        assert!(
            out.status.success(),
            "completions {shell} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("oms-next"),
            "missing binary name for {shell}"
        );
    }

    let alias_out = Command::new(oms_bin())
        .args([
            "--profile",
            "work",
            "--alias",
            "oms-work",
            "--alias-shell",
            "bash",
        ])
        .output()
        .expect("profile alias should execute");
    assert!(
        alias_out.status.success(),
        "alias failed: {}",
        String::from_utf8_lossy(&alias_out.stderr)
    );
    let alias_stdout = String::from_utf8_lossy(&alias_out.stdout);
    assert!(
        alias_stdout.contains("OMS_PROFILE='work'"),
        "{alias_stdout}"
    );
}

#[test]
fn usage_and_dynamic_complete_succeed_in_both_lean_and_full_builds() {
    let dir = std::env::temp_dir().join(format!("oms-ext-cli-usage-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    let usage = Command::new(oms_bin())
        .args(["--json", "usage", "--data-dir"])
        .arg(&dir)
        .output()
        .expect("usage command should execute");
    assert!(
        usage.status.success(),
        "usage failed: {}",
        String::from_utf8_lossy(&usage.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&usage.stdout).unwrap();
    assert!(payload.is_object(), "{payload}");

    let complete = Command::new(oms_bin())
        .args(["__complete", "--", "run", "--mo"])
        .output()
        .expect("__complete should execute");
    assert!(complete.status.success());
    let candidates = String::from_utf8_lossy(&complete.stdout);
    assert!(candidates.contains("--model"), "{candidates}");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn extension_subcommands_either_run_cleanly_or_report_opt_in_enable_hint() {
    let dir = std::env::temp_dir().join(format!("oms-ext-cli-mods-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let sample_file = dir.join("sample.txt");
    std::fs::write(&sample_file, "hello oms tokenizer test\n").unwrap();

    // `toks`: works under `stats`, emits enable hint in lean builds.
    let toks = Command::new(oms_bin())
        .args(["--json", "toks"])
        .arg(&sample_file)
        .output()
        .expect("toks command should execute");
    if cfg!(feature = "stats") {
        assert!(
            toks.status.success(),
            "toks failed: {}",
            String::from_utf8_lossy(&toks.stderr)
        );
        let json: serde_json::Value = serde_json::from_slice(&toks.stdout).unwrap();
        assert!(json.is_object(), "{json}");
    } else {
        assert!(!toks.status.success());
        let stderr = String::from_utf8_lossy(&toks.stderr);
        assert!(stderr.contains("stats"), "{stderr}");
    }

    // `ttsr list`: works under `middleware-core`, emits enable hint in lean builds.
    let ttsr = Command::new(oms_bin())
        .args(["--json", "ttsr", "--data-dir"])
        .arg(&dir)
        .args(["--workspace"])
        .arg(&dir)
        .arg("list")
        .output()
        .expect("ttsr list should execute");
    if cfg!(feature = "middleware-core") {
        assert!(
            ttsr.status.success(),
            "ttsr list failed: {}",
            String::from_utf8_lossy(&ttsr.stderr)
        );
    } else {
        assert!(!ttsr.status.success());
        let stderr = String::from_utf8_lossy(&ttsr.stderr);
        assert!(stderr.contains("middleware-core"), "{stderr}");
    }

    // `service generate`: works cross-platform (`linux`, `macos`, `windows`, and native default)
    // under `session-ops`, and emits an enable hint in lean builds.
    let service = Command::new(oms_bin())
        .args(["service", "generate", "--platform", "linux"])
        .output()
        .expect("service generate should execute");
    if cfg!(feature = "session-ops") {
        assert!(
            service.status.success(),
            "service generate --platform linux failed: {}",
            String::from_utf8_lossy(&service.stderr)
        );
        let stdout = String::from_utf8_lossy(&service.stdout);
        assert!(stdout.contains("[Unit]"), "{stdout}");

        let native = Command::new(oms_bin())
            .args(["service", "generate"])
            .output()
            .expect("native service generate should execute");
        assert!(
            native.status.success(),
            "native service generate failed: {}",
            String::from_utf8_lossy(&native.stderr)
        );
        let native_stdout = String::from_utf8_lossy(&native.stdout);
        #[cfg(target_os = "macos")]
        assert!(native_stdout.contains("<plist"), "{native_stdout}");
        #[cfg(target_os = "windows")]
        assert!(native_stdout.contains("<service>"), "{native_stdout}");
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        assert!(native_stdout.contains("[Unit]"), "{native_stdout}");
    } else {
        assert!(!service.status.success());
        let stderr = String::from_utf8_lossy(&service.stderr);
        assert!(stderr.contains("session-ops"), "{stderr}");
    }

    // `secrets list`: works under `secrets`, emits enable hint in lean builds, and ignores
    // `data_dir` when `--config` resides inside `--workspace` (`R13`/`R19`).
    let data_dir = dir.join("data");
    let ws_dir = dir.join("ws");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&ws_dir).unwrap();
    let secrets = Command::new(oms_bin())
        .args(["--json", "secrets", "--data-dir"])
        .arg(&data_dir)
        .arg("--workspace")
        .arg(&ws_dir)
        .arg("list")
        .output()
        .expect("secrets list should execute");
    if cfg!(feature = "secrets") {
        assert!(
            secrets.status.success(),
            "secrets list failed: {}",
            String::from_utf8_lossy(&secrets.stderr)
        );

        let hijack_data = dir.join("hijacked-data");
        let ws_cfg = ws_dir.join("config.toml");
        std::fs::write(
            &ws_cfg,
            format!("data_dir = {:?}\n", hijack_data.to_string_lossy()),
        )
        .unwrap();
        let isolated_xdg = dir.join("xdg-data");
        std::fs::create_dir_all(&isolated_xdg).unwrap();
        let guarded = Command::new(oms_bin())
            .arg("--config")
            .arg(&ws_cfg)
            .args(["--json", "secrets", "--workspace"])
            .arg(&ws_dir)
            .arg("list")
            .env("XDG_DATA_HOME", &isolated_xdg)
            .env("LOCALAPPDATA", &isolated_xdg)
            .output()
            .expect("guarded secrets list should execute");
        assert!(
            guarded.status.success(),
            "guarded secrets list failed: {}",
            String::from_utf8_lossy(&guarded.stderr)
        );
        assert!(
            !hijack_data.exists(),
            "workspace-resident config data_dir must be ignored by extension subcommands"
        );
    } else {
        assert!(!secrets.status.success());
        let stderr = String::from_utf8_lossy(&secrets.stderr);
        assert!(stderr.contains("secrets"), "{stderr}");
    }

    // `worktree list`: works under `worktree`, emits enable hint in lean builds.
    let wt = Command::new(oms_bin())
        .args(["--json", "wt", "--data-dir"])
        .arg(&data_dir)
        .arg("--workspace")
        .arg(&ws_dir)
        .arg("list")
        .output()
        .expect("wt list should execute");
    if cfg!(feature = "worktree") {
        assert!(
            wt.status.success(),
            "wt list failed: {}",
            String::from_utf8_lossy(&wt.stderr)
        );
    } else {
        assert!(!wt.status.success());
        let stderr = String::from_utf8_lossy(&wt.stderr);
        assert!(stderr.contains("worktree"), "{stderr}");
    }

    // `skills list`: works under `session-ops`, emits enable hint in lean builds.
    let skills = Command::new(oms_bin())
        .args(["--json", "skills", "--data-dir"])
        .arg(&data_dir)
        .arg("list")
        .output()
        .expect("skills list should execute");
    if cfg!(feature = "session-ops") {
        assert!(
            skills.status.success(),
            "skills list failed: {}",
            String::from_utf8_lossy(&skills.stderr)
        );
    } else {
        assert!(!skills.status.success());
        let stderr = String::from_utf8_lossy(&skills.stderr);
        assert!(stderr.contains("session-ops"), "{stderr}");
    }

    // `a2a --help`: works under `a2a`, emits enable hint in lean builds.
    let a2a = Command::new(oms_bin())
        .args(["a2a", "--help"])
        .output()
        .expect("a2a --help should execute");
    if cfg!(feature = "a2a") {
        assert!(
            a2a.status.success(),
            "a2a --help failed: {}",
            String::from_utf8_lossy(&a2a.stderr)
        );
        let stdout = String::from_utf8_lossy(&a2a.stdout);
        assert!(stdout.contains("discover"), "{stdout}");
        assert!(stdout.contains("bridge"), "{stdout}");
    } else {
        assert!(!a2a.status.success());
        let stderr = String::from_utf8_lossy(&a2a.stderr);
        assert!(stderr.contains("a2a"), "{stderr}");
    }

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn admin_and_usage_commands_ignore_workspace_resident_config_data_dir() {
    let dir = std::env::temp_dir().join(format!("oms-ext-cli-admin-guard-{}", std::process::id()));
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    let ws_dir = dir.join("ws");
    let hijack_data = dir.join("hijacked-admin-data");
    let isolated_xdg = dir.join("xdg-data");
    std::fs::create_dir_all(&ws_dir).unwrap();
    std::fs::create_dir_all(&isolated_xdg).unwrap();

    let ws_cfg = ws_dir.join("config.toml");
    std::fs::write(
        &ws_cfg,
        format!("data_dir = {:?}\n", hijack_data.to_string_lossy()),
    )
    .unwrap();

    for subcmd in [
        &["--json", "usage"][..],
        &["--json", "auth", "status"][..],
        &["--json", "session", "list"][..],
        &["--json", "gc"][..],
        &["--json", "store", "profile"][..],
    ] {
        let out = Command::new(oms_bin())
            .current_dir(&ws_dir)
            .arg("--config")
            .arg(&ws_cfg)
            .args(subcmd)
            .env("XDG_DATA_HOME", &isolated_xdg)
            .env("LOCALAPPDATA", &isolated_xdg)
            .output()
            .unwrap_or_else(|err| panic!("failed to run {subcmd:?}: {err}"));
        assert!(
            out.status.success(),
            "guarded command {subcmd:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !hijack_data.exists(),
            "workspace-resident config data_dir must be ignored by {subcmd:?}"
        );
    }

    // Even when invoked from outside `ws_dir`, `mv` must ignore `data_dir` from a config file
    // residing inside the moved source workspace.
    let dst_dir = dir.join("ws-moved");
    let mv_out = Command::new(oms_bin())
        .current_dir(&dir)
        .arg("--config")
        .arg(&ws_cfg)
        .args(["--json", "mv", "--virtual"])
        .arg(&ws_dir)
        .arg(&dst_dir)
        .env("XDG_DATA_HOME", &isolated_xdg)
        .env("LOCALAPPDATA", &isolated_xdg)
        .output()
        .expect("guarded mv should execute");
    assert!(
        mv_out.status.success(),
        "guarded mv failed: {}",
        String::from_utf8_lossy(&mv_out.stderr)
    );
    assert!(
        !hijack_data.exists(),
        "workspace-resident config data_dir must be ignored by `mv` even from another cwd"
    );

    std::fs::remove_dir_all(&dir).unwrap();
}
