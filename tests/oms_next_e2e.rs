//! End-to-end & unit integration tests for `oms-next` across lean default,
//! custom picked module subsets, and full feature builds.

#![forbid(unsafe_code)]
#![allow(clippy::let_underscore_must_use, reason = "test code")]

#[cfg(all(unix, feature = "frontend-tui"))]
#[path = "support/terminal.rs"]
mod terminal;
#[path = "support/user_dirs.rs"]
mod user_dirs;

use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use oms_next::{
    config::{
        ExecutionModeChoice, MemoryBackendChoice, ObserverChoice, OmsNextConfig, ToolPackPreset,
        resolve_workspace_policy,
    },
    modules::{
        all_module_entries, compiled_module_features, format_enable_hint, normalize_feature_list,
        resolve_module_features,
    },
    providers::{ProviderKind, discover_provider_statuses, parse_model_target},
    tools::all_tool_infos,
};
use serde_json::Value;

static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "oms-next-e2e-{label}-{}-{seq}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn oms_next_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oms-next"))
}

#[test]
fn module_catalog_covers_all_opt_in_repos_and_resolves_aliases() {
    let entries = all_module_entries();
    assert_eq!(
        entries.len(),
        41,
        "expected 10 providers + 19 tools + 12 other modules"
    );

    assert_eq!(
        resolve_module_features("anthropic").unwrap(),
        vec!["provider-anthropic"]
    );
    assert_eq!(
        resolve_module_features("claude").unwrap(),
        vec!["provider-anthropic"]
    );
    assert_eq!(
        resolve_module_features("gemini").unwrap(),
        vec!["provider-google"]
    );
    assert_eq!(
        resolve_module_features("grok").unwrap(),
        vec!["provider-xai"]
    );
    assert_eq!(
        resolve_module_features("beads").unwrap(),
        vec!["tool-board"]
    );
    assert_eq!(resolve_module_features("edit").unwrap(), vec!["tool-edit"]);
    assert_eq!(
        resolve_module_features("hashline").unwrap(),
        vec!["tool-edit"]
    );
    assert_eq!(
        resolve_module_features("mnemopi").unwrap(),
        vec!["memory-mnemopi"]
    );
    assert_eq!(
        resolve_module_features("acp").unwrap(),
        vec!["frontend-acp"]
    );
    assert_eq!(
        resolve_module_features("copilot").unwrap(),
        vec!["provider-copilot"]
    );
    assert_eq!(
        resolve_module_features("github-copilot").unwrap(),
        vec!["provider-copilot"]
    );
    assert_eq!(resolve_module_features("web").unwrap(), vec!["tool-web"]);
    assert_eq!(resolve_module_features("fetch").unwrap(), vec!["tool-web"]);
    assert_eq!(resolve_module_features("auth").unwrap(), vec!["auth"]);
    assert_eq!(
        resolve_module_features("context").unwrap(),
        vec!["context-discovery"]
    );
    assert_eq!(resolve_module_features("all-providers").unwrap().len(), 10);
    assert_eq!(resolve_module_features("all-tools").unwrap().len(), 19);
    assert_eq!(resolve_module_features("a2a").unwrap(), vec!["a2a"]);
    assert_eq!(resolve_module_features("agent2agent").unwrap(), vec!["a2a"]);
    assert_eq!(resolve_module_features("wt").unwrap(), vec!["worktree"]);
    assert_eq!(resolve_module_features("commit").unwrap(), vec!["tool-git"]);
    assert_eq!(
        resolve_module_features("github").unwrap(),
        vec!["tool-forge"]
    );
    assert_eq!(
        resolve_module_features("ast-grep").unwrap(),
        vec!["tool-ast"]
    );
    assert_eq!(resolve_module_features("docs").unwrap(), vec!["tool-docs"]);
    assert_eq!(resolve_module_features("eval").unwrap(), vec!["tool-eval"]);
    assert_eq!(
        resolve_module_features("todo").unwrap(),
        vec!["tool-interact"]
    );
    assert_eq!(
        resolve_module_features("rpc").unwrap(),
        vec!["frontend-rpc"]
    );
    assert_eq!(resolve_module_features("secrets").unwrap(), vec!["secrets"]);
    assert_eq!(resolve_module_features("toks").unwrap(), vec!["stats"]);
    assert_eq!(
        resolve_module_features("export-html").unwrap(),
        vec!["session-ops"]
    );
    assert!(resolve_module_features("nonexistent-widget").is_err());

    let normalized = normalize_feature_list(&[
        "anthropic".to_owned(),
        "provider-anthropic".to_owned(),
        "files".to_owned(),
        "tui".to_owned(),
    ]);
    assert_eq!(
        normalized,
        vec![
            "frontend-tui".to_owned(),
            "provider-anthropic".to_owned(),
            "tool-files".to_owned()
        ]
    );

    let hint = format_enable_hint("tool-board", Some("oms/tool-board"));
    assert!(hint.contains("oms-next module enable tool-board"));
    assert!(hint.contains("oms/tool-board"));
}

#[test]
fn parse_model_target_handles_efforts_ollama_tags_and_openrouter_slugs() {
    assert_eq!(
        parse_model_target("anthropic/claude-sonnet-4-6:high"),
        (
            Some(ProviderKind::Anthropic),
            "claude-sonnet-4-6".to_owned(),
            Some("high".to_owned())
        )
    );
    // Ollama `:32b` tag must NOT be stripped as an effort level
    assert_eq!(
        parse_model_target("ollama/qwen3:32b"),
        (Some(ProviderKind::Ollama), "qwen3:32b".to_owned(), None)
    );
    assert_eq!(
        parse_model_target("ollama/qwen3:32b:low"),
        (
            Some(ProviderKind::Ollama),
            "qwen3:32b".to_owned(),
            Some("low".to_owned())
        )
    );
    // OpenRouter multi-segment slugs preserve vendor/model
    assert_eq!(
        parse_model_target("openrouter/anthropic/claude-sonnet-4:medium"),
        (
            Some(ProviderKind::OpenRouter),
            "anthropic/claude-sonnet-4".to_owned(),
            Some("medium".to_owned())
        )
    );
    // Bedrock `:0` version suffix preserved
    assert_eq!(
        parse_model_target("bedrock/us.anthropic.claude-sonnet-4-20250514-v1:0"),
        (
            Some(ProviderKind::Bedrock),
            "us.anthropic.claude-sonnet-4-20250514-v1:0".to_owned(),
            None
        )
    );
    assert_eq!(
        parse_model_target("gpt-5.4:xhigh"),
        (None, "gpt-5.4".to_owned(), Some("xhigh".to_owned()))
    );
}

#[test]
fn config_saves_atomically_0600_refuses_symlinks_and_protects_workspace() {
    let dir = temp_dir("cfg");
    let cfg_path = dir.join("config.toml");

    let cfg = OmsNextConfig {
        enabled_modules: vec![
            "frontend-tui".to_owned(),
            "provider-anthropic".to_owned(),
            "tool-files".to_owned(),
        ],
        default_provider: Some("anthropic".to_owned()),
        default_model: Some("claude-sonnet-4-6".to_owned()),
        memory: MemoryBackendChoice::Local,
        observer: ObserverChoice::Off,
        mode: ExecutionModeChoice::Plan,
        theme: "amethyst".to_owned(),
        composer_shape: "band".to_owned(),
        ..OmsNextConfig::default()
    };

    cfg.save_to_path(&cfg_path).expect("save config");
    oms_platform_user::private::check_owner_only(&cfg_path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    let loaded = OmsNextConfig::load_from_path(&cfg_path).expect("load config");
    assert_eq!(loaded, cfg);

    // Symlink refusal. Creating one on Windows needs a privilege that a test runner can lack.
    #[cfg(unix)]
    {
        let victim = dir.join("victim.txt");
        fs::write(&victim, b"untouched").unwrap();
        let sym = dir.join("symlink.toml");
        std::os::unix::fs::symlink(&victim, &sym).unwrap();
        assert!(oms_next::config::write_private_file(&sym, b"overwrite").is_err());
        assert_eq!(fs::read(&victim).unwrap(), b"untouched");
    }

    // Explicit data-dir inside workspace fails closed
    let ws = dir.join("proj");
    let data_inside = ws.join("data");
    fs::create_dir_all(&data_inside).unwrap();
    assert!(resolve_workspace_policy(&ws, &data_inside, true).is_err());

    let data_outside = dir.join("data");
    fs::create_dir_all(&data_outside).unwrap();
    let (_, expose) =
        resolve_workspace_policy(&ws, &data_outside, true).expect("external data dir");
    assert!(expose);

    assert_eq!(
        ToolPackPreset::parse("files,board"),
        ToolPackPreset::Custom(vec!["files".to_owned(), "board".to_owned()])
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_doctor_init_module_toggle_providers_tools_and_memory_json_roundtrip() {
    let dir = temp_dir("cli-roundtrip");
    let cfg_path = dir.join("oms-next.toml");
    let data_dir = dir.join("data");
    let ws_dir = dir.join("workspace");
    fs::create_dir_all(&ws_dir).unwrap();

    // 1. `oms-next init --yes --modules tui,anthropic,files,mnemopi`
    let init_out = Command::new(oms_next_bin())
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "init",
            "--yes",
            "--modules",
            "tui,anthropic,files,mnemopi",
            "--provider",
            "anthropic",
            "--model",
            "claude-sonnet-4-6",
            "--theme",
            "amethyst",
            "--shape",
            "band",
        ])
        .output()
        .expect("run init");
    assert!(
        init_out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    let saved = OmsNextConfig::load_from_path(&cfg_path).unwrap();
    assert_eq!(
        saved.enabled_modules,
        vec![
            "frontend-tui".to_owned(),
            "memory-mnemopi".to_owned(),
            "provider-anthropic".to_owned(),
            "tool-files".to_owned()
        ]
    );
    assert_eq!(saved.default_provider.as_deref(), Some("anthropic"));
    assert_eq!(saved.theme, "amethyst");

    // 2. `oms-next module enable board` and `disable mnemopi`
    let en_out = Command::new(oms_next_bin())
        .args([
            "--json",
            "--config",
            cfg_path.to_str().unwrap(),
            "module",
            "enable",
            "board",
        ])
        .output()
        .expect("module enable");
    assert!(en_out.status.success());
    let dis_out = Command::new(oms_next_bin())
        .args([
            "--json",
            "--config",
            cfg_path.to_str().unwrap(),
            "module",
            "disable",
            "mnemopi",
        ])
        .output()
        .expect("module disable");
    assert!(dis_out.status.success());
    let updated = OmsNextConfig::load_from_path(&cfg_path).unwrap();
    assert!(updated.enabled_modules.contains(&"tool-board".to_owned()));
    assert!(
        !updated
            .enabled_modules
            .contains(&"memory-mnemopi".to_owned())
    );

    // 3. `oms-next doctor --json`
    let doc_out = Command::new(oms_next_bin())
        .args([
            "--json",
            "--config",
            cfg_path.to_str().unwrap(),
            "doctor",
            "--workspace",
            ws_dir.to_str().unwrap(),
            "--data-dir",
            data_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run doctor");
    assert!(
        doc_out.status.success(),
        "doctor failed: {}",
        String::from_utf8_lossy(&doc_out.stderr)
    );
    let doc_json: Value = serde_json::from_slice(&doc_out.stdout).expect("doctor json");
    assert_eq!(doc_json["verus"]["total_proofs"], 1522);
    assert_eq!(
        doc_json["paths"]["config_path"].as_str(),
        cfg_path.to_str(),
        "doctor must report the --config file"
    );
    assert_eq!(doc_json["paths"]["config_exists"], true);
    assert_eq!(doc_json["verus"]["kernels"].as_array().unwrap().len(), 9);
    assert!(
        doc_json["verus"]["integrated_in_runtime_path"]
            .as_u64()
            .unwrap()
            >= 5
    );
    assert_eq!(doc_json["providers"].as_array().unwrap().len(), 10);
    assert_eq!(doc_json["tools"].as_array().unwrap().len(), 19);
    assert_eq!(
        doc_json["modules"]["compiled_features"]
            .as_array()
            .unwrap()
            .len(),
        compiled_module_features().len()
    );

    // 4. `oms-next providers --json`, `tools --json`, `memory status --json`
    let prov_out = Command::new(oms_next_bin())
        .args([
            "--json",
            "--config",
            cfg_path.to_str().unwrap(),
            "providers",
        ])
        .output()
        .expect("providers");
    assert!(prov_out.status.success());
    let prov_json: Value = serde_json::from_slice(&prov_out.stdout).unwrap();
    assert_eq!(
        prov_json["providers"].as_array().unwrap().len(),
        discover_provider_statuses(None).len()
    );

    let tools_out = Command::new(oms_next_bin())
        .args(["--json", "tools"])
        .output()
        .expect("tools");
    assert!(tools_out.status.success());
    let tools_json: Value = serde_json::from_slice(&tools_out.stdout).unwrap();
    assert_eq!(
        tools_json["tools"].as_array().unwrap().len(),
        all_tool_infos().len()
    );

    let mem_out = Command::new(oms_next_bin())
        .args([
            "--json",
            "--config",
            cfg_path.to_str().unwrap(),
            "memory",
            "status",
            "--data-dir",
            data_dir.to_str().unwrap(),
        ])
        .output()
        .expect("memory status");
    assert!(
        mem_out.status.success(),
        "memory status failed: {}",
        String::from_utf8_lossy(&mem_out.stderr)
    );
    let mem_json: Value = serde_json::from_slice(&mem_out.stdout).unwrap();
    assert!(mem_json["backend"].is_string());

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(feature = "tool-board")]
#[test]
fn cli_beads_dag_lifecycle_add_dep_ready_claim_close() {
    let dir = temp_dir("beads");
    let ws = dir.join("proj");
    fs::create_dir_all(&ws).unwrap();

    // Add bead A (blocker) and bead B (child)
    let add_a = Command::new(oms_next_bin())
        .args([
            "--json",
            "beads",
            "--workspace",
            ws.to_str().unwrap(),
            "add",
            "Build verified core",
            "--priority",
            "1",
            "--actor",
            "alice",
        ])
        .output()
        .expect("add bead A");
    assert!(
        add_a.status.success(),
        "{}",
        String::from_utf8_lossy(&add_a.stderr)
    );
    let a_json: Value = serde_json::from_slice(&add_a.stdout).unwrap();
    let id_a = a_json["id"].as_str().unwrap().to_owned();

    let add_b = Command::new(oms_next_bin())
        .args([
            "--json",
            "beads",
            "--workspace",
            ws.to_str().unwrap(),
            "add",
            "Publish release",
            "--priority",
            "2",
            "--actor",
            "alice",
        ])
        .output()
        .expect("add bead B");
    assert!(add_b.status.success());
    let b_json: Value = serde_json::from_slice(&add_b.stdout).unwrap();
    let id_b = b_json["id"].as_str().unwrap().to_owned();

    // B depends on A
    let dep = Command::new(oms_next_bin())
        .args([
            "--json",
            "beads",
            "--workspace",
            ws.to_str().unwrap(),
            "dep",
            &id_b,
            &id_a,
        ])
        .output()
        .expect("dep");
    assert!(
        dep.status.success(),
        "{}",
        String::from_utf8_lossy(&dep.stderr)
    );

    // Only A should be in ready frontier!
    let ready1 = Command::new(oms_next_bin())
        .args([
            "--json",
            "beads",
            "--workspace",
            ws.to_str().unwrap(),
            "ready",
        ])
        .output()
        .expect("ready1");
    assert!(ready1.status.success());
    let r1: Value = serde_json::from_slice(&ready1.stdout).unwrap();
    let ready_ids: Vec<&str> = r1
        .as_array()
        .unwrap()
        .iter()
        .map(|bead| bead["id"].as_str().unwrap())
        .collect();
    assert_eq!(ready_ids, vec![id_a.as_str()]);

    // Claim & close A -> B automatically becomes ready!
    let claim_a = Command::new(oms_next_bin())
        .args([
            "--json",
            "beads",
            "--workspace",
            ws.to_str().unwrap(),
            "claim",
            &id_a,
            "--actor",
            "alice",
        ])
        .output()
        .expect("claim A");
    assert!(claim_a.status.success());

    let close_a = Command::new(oms_next_bin())
        .args([
            "--json",
            "beads",
            "--workspace",
            ws.to_str().unwrap(),
            "close",
            &id_a,
            "--reason",
            "verified with Verus proofs",
        ])
        .output()
        .expect("close A");
    assert!(close_a.status.success());

    let ready2 = Command::new(oms_next_bin())
        .args([
            "--json",
            "beads",
            "--workspace",
            ws.to_str().unwrap(),
            "ready",
        ])
        .output()
        .expect("ready2");
    assert!(ready2.status.success());
    let r2: Value = serde_json::from_slice(&ready2.stdout).unwrap();
    let ready_ids_after: Vec<&str> = r2
        .as_array()
        .unwrap()
        .iter()
        .map(|bead| bead["id"].as_str().unwrap())
        .collect();
    assert_eq!(ready_ids_after, vec![id_b.as_str()]);

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(not(feature = "tool-board"))]
#[test]
fn cli_beads_prints_clean_enable_hint_in_lean_build() {
    let dir = temp_dir("beads-lean");
    let out = Command::new(oms_next_bin())
        .args(["beads", "--workspace", dir.to_str().unwrap(), "list"])
        .output()
        .expect("beads lean");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("oms-next module enable tool-board"),
        "expected clean enable hint, got: {stderr}"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// The terminal UI in a real terminal. Windows has another kind of pseudoterminal, which the test
/// code does not support.
#[cfg(all(unix, feature = "frontend-tui"))]
mod terminal_ui {
    use std::{
        path::Path,
        time::{Duration, Instant},
    };

    use super::{
        terminal::{TerminalProgram, contains},
        user_dirs::{config_path, set_home},
        *,
    };

    /// The folders of one user, with the UI started without a provider.
    fn start_offline(dir: &Path, config: &Path) -> TerminalProgram {
        let workspace = dir.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let mut command = Command::new(oms_next_bin());
        set_home(&mut command, &dir.join("home"))
            .arg("--config")
            .arg(config)
            .args(["tui", "--offline", "--workspace"])
            .arg(workspace)
            .arg("--data-dir")
            .arg(dir.join("data"));
        let ui = TerminalProgram::start(command);
        ui.wait_for("the UI shows its first frame", |output| {
            contains(output, "offline") && cursor_column(output).is_some()
        });
        ui
    }

    /// Where the last frame put the visible cursor.
    fn cursor_column(output: &[u8]) -> Option<u16> {
        const SHOW_CURSOR: &str = "\x1b[?25h\x1b[";
        let text = String::from_utf8_lossy(output);
        let (_, position) = text.rsplit_once(SHOW_CURSOR)?;
        let (position, _) = position.split_once('H')?;
        position.split_once(';')?.1.parse().ok()
    }

    #[test]
    fn it_renders_the_chrome_and_exits_cleanly() {
        let dir = temp_dir("tui-pty");
        let mut ui = start_offline(&dir, &dir.join("config.toml"));
        ui.wait_for("the version is shown", |output| contains(output, "v0.2.0"));
        ui.send(b"\x03");
        let (status, output) = ui.finish();
        assert!(
            status.success(),
            "{status}: {}",
            String::from_utf8_lossy(&output)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Whether these words come one after the other. The program jumps over the spaces.
    #[cfg(not(any(feature = "mesh", feature = "tool-board")))]
    fn contains_words(output: &[u8], text: &str) -> bool {
        let output = String::from_utf8_lossy(output);
        let mut rest = &*output;
        text.split_whitespace().all(|word| {
            rest.split_once(word)
                .inspect(|(_, behind)| rest = behind)
                .is_some()
        })
    }

    /// Commands of modules that are not in this build tell how to get them. They are no prompts.
    #[cfg(not(any(feature = "mesh", feature = "tool-board")))]
    #[test]
    fn commands_of_missing_modules_say_how_to_enable_them() {
        let dir = temp_dir("tui-lean");
        for (command, feature) in [
            ("/swarm add Scout look around", "mesh"),
            ("/mesh", "mesh"),
            ("/irc #main hello", "mesh"),
            ("/forum hot", "tool-board"),
        ] {
            let mut ui = start_offline(&dir, &dir.join("config.toml"));
            let start = cursor_column(&ui.output()).unwrap();
            let end = start + u16::try_from(command.len()).unwrap();
            ui.send(command.as_bytes());
            ui.wait_for(command, |output| cursor_column(output) == Some(end));
            ui.send(b"\r");
            let hint = format!("oms-next module enable {feature} && oms-next module apply");
            ui.wait_for(&hint, |output| contains_words(output, &hint));
            ui.send(b"\x03");
            let (status, _) = ui.finish();
            assert!(status.success(), "{command}: {status}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn it_restores_the_terminal_and_exits_on_sigterm() {
        let dir = temp_dir("tui-sigterm");
        let ui = start_offline(&dir, &dir.join("config.toml"));
        ui.terminate();
        let (status, output) = ui.finish();
        assert_eq!(status.code(), Some(1));
        let output = String::from_utf8_lossy(&output);
        let (_, restored) = output
            .rsplit_once("\x1b[?1049l")
            .expect("the alternate screen was not left");
        assert!(restored.contains("error: interrupted"), "{restored}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_encoding_of_backspace_deletes_a_character() {
        let dir = temp_dir("tui-backspace");
        let config = dir.join("config.toml");
        for backspace in ["\x7f", "\x08", "\x1b[127u", "\x1b[8u"] {
            let mut ui = start_offline(&dir, &config);
            let start = cursor_column(&ui.output()).unwrap();
            ui.send(b"abc");
            ui.wait_for("the draft is shown", |output| {
                cursor_column(output) == Some(start + 3)
            });
            ui.send(backspace.as_bytes());
            ui.wait_for(&format!("{backspace:?} deletes a character"), |output| {
                cursor_column(output) == Some(start + 2)
            });
            // First Ctrl+C clears a non-empty composer draft; second Ctrl+C exits.
            ui.send(b"\x03");
            ui.wait_for("first Ctrl+C clears the remaining draft", |output| {
                cursor_column(output) == Some(start)
            });
            ui.send(b"\x03");
            assert!(ui.finish().0.success());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_theme_is_saved_only_in_the_config_file_in_use() {
        let dir = temp_dir("tui-config");
        let default_path = config_path(&dir.join("home"));
        let default_config = OmsNextConfig {
            theme: "light".to_owned(),
            composer_shape: "box".to_owned(),
            ..OmsNextConfig::default()
        };
        default_config.save_to_path(&default_path).unwrap();
        let used_path = dir.join("used.toml");
        OmsNextConfig::default().save_to_path(&used_path).unwrap();

        let mut ui = start_offline(&dir, &used_path);
        ui.send(b"/theme amethyst\r");
        let saved_theme = || OmsNextConfig::load_from_path(&used_path).unwrap().theme;
        let deadline = Instant::now() + Duration::from_secs(20);
        while saved_theme() != "amethyst" {
            assert!(Instant::now() < deadline, "the theme was not saved");
            std::thread::sleep(Duration::from_millis(10));
        }
        ui.send(b"\x03");
        assert!(ui.finish().0.success());

        assert_eq!(
            OmsNextConfig::load_from_path(&default_path).unwrap(),
            default_config
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(feature = "frontend-acp")]
#[test]
fn cli_acp_stdio_initialize_handshake_responds_with_valid_jsonrpc() {
    use std::io::Write;
    let dir = temp_dir("acp-stdio");
    let ws = dir.join("workspace");
    let data_dir = dir.join("data");
    fs::create_dir_all(&ws).unwrap();

    let mut child = Command::new(oms_next_bin())
        .args([
            "acp",
            "--workspace",
            ws.to_str().unwrap(),
            "--data-dir",
            data_dir.to_str().unwrap(),
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn oms-next acp");

    {
        let stdin = child.stdin.as_mut().unwrap();
        let init_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientCapabilities": {}
            }
        });
        writeln!(stdin, "{init_req}").unwrap();
        let load_missing = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/load",
            "params": {
                "sessionId": "sess-9999"
            }
        });
        writeln!(stdin, "{load_missing}").unwrap();
        stdin.flush().unwrap();
    }

    let output = child.wait_with_output().expect("wait acp");
    assert!(
        output.status.success(),
        "acp failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(
        lines.len() >= 2,
        "expected 2 JSON-RPC responses, got: {stdout}"
    );
    let resp: Value = serde_json::from_str(lines[0]).expect("valid JSON-RPC response");
    assert_eq!(resp["jsonrpc"], "2.0");
    assert_eq!(resp["id"], 1);
    assert!(resp["result"]["agentInfo"]["name"].is_string());

    // A session that does not exist is an error, and is not created.
    let load_resp: Value = serde_json::from_str(lines[1]).expect("valid load JSON-RPC response");
    assert_eq!(load_resp["id"], 2);
    assert!(
        load_resp["error"].is_object(),
        "expected SessionNotFound error, got {load_resp}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(all(feature = "provider-openai", feature = "tool-files"))]
#[tokio::test]
async fn cli_run_executes_confined_file_read_against_local_mock_chat_completions_server() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    let dir = temp_dir("run-mock");
    let ws = dir.join("workspace");
    let data_dir = dir.join("data");
    let cfg_path = dir.join("config.toml");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("secret_greeting.txt"), "OMS-NEXT-MODULAR-OK-777\n").unwrap();

    // Minimal local HTTP/1.1 mock OpenAI Chat Completions SSE server:
    // Turn 1: asks to call `read_file` on workspace/secret_greeting.txt
    // Turn 2: echoes back the read content
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server_task = tokio::spawn(async move {
        for turn in 0..2 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 65536];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let body = if turn == 0 {
                concat!(
                    "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call_rf_1\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"root_handle\\\":\\\"workspace\\\",\\\"path\\\":\\\"secret_greeting.txt\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
                    "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":8,\"total_tokens\":18}}\n\n",
                    "data: [DONE]\n\n"
                )
                .to_owned()
            } else {
                assert!(
                    req.contains("OMS-NEXT-MODULAR-OK-777"),
                    "Turn 2 request should contain file tool output: {req}"
                );
                concat!(
                    "data: {\"id\":\"chatcmpl-2\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Read verified: OMS-NEXT-MODULAR-OK-777\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"id\":\"chatcmpl-2\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":20,\"completion_tokens\":12,\"total_tokens\":32}}\n\n",
                    "data: [DONE]\n\n"
                )
                .to_owned()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            sock.shutdown().await.unwrap();
        }
    });

    let endpoint = format!("http://{addr}/v1/chat/completions");
    let bin = oms_next_bin();
    let out = tokio::task::spawn_blocking(move || {
        Command::new(bin)
            .env("OPENAI_API_KEY", "sk-test-local-mock-key-99999")
            .args([
                "--json",
                "--config",
                cfg_path.to_str().unwrap(),
                "run",
                "Read secret_greeting.txt from the workspace",
                "--workspace",
                ws.to_str().unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--provider",
                "openai",
                "--model",
                "mock-model",
                "--endpoint",
                &endpoint,
                "--tools",
                "files",
                "--memory",
                "local",
                "--observer",
                "off",
                "--auto-approve",
            ])
            .output()
            .expect("run oms-next run")
    })
    .await
    .unwrap();

    assert!(
        out.status.success(),
        "oms-next run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Only now: a program that ended early never connects, and the server would wait forever.
    server_task.await.unwrap();
    let json: Value = serde_json::from_slice(&out.stdout).expect("run json output");
    assert_eq!(json["final_text"], "Read verified: OMS-NEXT-MODULAR-OK-777");
    assert_eq!(json["steps_executed"], 2);

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(not(feature = "provider-bedrock"))]
#[test]
fn cli_bedrock_models_prints_clean_enable_hint_in_lean_build() {
    let out = Command::new(oms_next_bin())
        .args(["bedrock", "models"])
        .output()
        .expect("run oms-next bedrock models");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("provider-bedrock"),
        "expected provider-bedrock enable hint in stderr, got: {stderr}"
    );
}

#[cfg(feature = "provider-bedrock")]
#[tokio::test]
async fn cli_run_bedrock_executes_dynamic_aws_profile_sigv4_with_guardrail_against_local_mock() {
    use oms_provider_bedrock::encode_eventstream_json_event;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    let dir = temp_dir("run-bedrock-e2e");
    let ws = dir.join("workspace");
    let data_dir = dir.join("data");
    let fake_home = dir.join("home");
    let aws_dir = fake_home.join(".aws");
    let cfg_path = dir.join("config.toml");
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&aws_dir).unwrap();

    fs::write(
        aws_dir.join("config"),
        "[profile bedrock-e2e]\nregion = us-west-2\n",
    )
    .unwrap();
    fs::write(
        aws_dir.join("credentials"),
        "[bedrock-e2e]\naws_access_key_id = AKIAE2EBEDROCK000001\naws_secret_access_key = e2e-secret-access-key-xyz\n",
    )
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server_task = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = Vec::with_capacity(8192);
        let header_end = loop {
            let mut tmp = [0u8; 1024];
            let n = sock.read(&mut tmp).await.unwrap();
            if n == 0 {
                break buf.len();
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let mut content_len = 0usize;
        for line in head.split("\r\n") {
            if let Some((name, value)) = line.split_once(':') {
                if name.trim().eq_ignore_ascii_case("content-length") {
                    content_len = value.trim().parse().unwrap_or(0);
                }
            }
        }
        let mut body = buf[header_end..].to_vec();
        if content_len > body.len() {
            let mut rest = vec![0u8; content_len - body.len()];
            sock.read_exact(&mut rest).await.unwrap();
            body.extend_from_slice(&rest);
        }

        // Verify SigV4 authorization scope uses profile region `us-west-2` (geo-compatible with `us.`)
        assert!(
            head.contains("POST /model/us.anthropic.claude-opus-4-7-v1%3A0/converse-stream"),
            "unexpected request line: {head}"
        );
        assert!(
            head.contains("AWS4-HMAC-SHA256 Credential=AKIAE2EBEDROCK000001/")
                && head.contains("/us-west-2/bedrock/aws4_request"),
            "missing expected SigV4 authorization in headers: {head}"
        );

        let parsed_body: Value = serde_json::from_slice(&body).expect("valid converse JSON");
        assert_eq!(
            parsed_body["guardrailConfig"]["guardrailIdentifier"],
            "gr-e2e-99"
        );
        assert_eq!(parsed_body["guardrailConfig"]["guardrailVersion"], "3");
        assert_eq!(parsed_body["guardrailConfig"]["trace"], "enabled");
        assert_eq!(
            parsed_body["additionalModelRequestFields"]["thinking"]["type"],
            "adaptive"
        );
        assert_eq!(
            parsed_body["additionalModelRequestFields"]["thinking"]["display"],
            "summarized"
        );
        assert_eq!(
            parsed_body["additionalModelRequestFields"]["thinking"]["block_binding"]["prefix_mismatch_behavior"],
            "drop_block"
        );
        assert_eq!(
            parsed_body["additionalModelRequestFields"]["output_config"]["effort"],
            "high"
        );

        let mut payload = Vec::new();
        payload.extend(
            encode_eventstream_json_event(
                "messageStart",
                &serde_json::json!({ "role": "assistant" }),
            )
            .unwrap(),
        );
        payload.extend(
            encode_eventstream_json_event(
                "contentBlockDelta",
                &serde_json::json!({ "contentBlockIndex": 0, "delta": { "text": "Bedrock E2E verified!" } }),
            )
            .unwrap(),
        );
        payload.extend(
            encode_eventstream_json_event(
                "messageStop",
                &serde_json::json!({ "stopReason": "end_turn" }),
            )
            .unwrap(),
        );
        payload.extend(
            encode_eventstream_json_event(
                "metadata",
                &serde_json::json!({ "usage": { "inputTokens": 15, "outputTokens": 5 } }),
            )
            .unwrap(),
        );

        let resp_head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.amazon.eventstream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        sock.write_all(resp_head.as_bytes()).await.unwrap();
        sock.write_all(&payload).await.unwrap();
        let _ = sock.shutdown().await;
    });

    let endpoint = format!("http://{addr}");
    let bin = oms_next_bin();
    let out = tokio::task::spawn_blocking(move || {
        user_dirs::set_home(&mut Command::new(bin), &fake_home)
            .env_remove("AWS_BEARER_TOKEN_BEDROCK")
            .env_remove("AWS_ACCESS_KEY_ID")
            .env_remove("AWS_SECRET_ACCESS_KEY")
            .env_remove("AWS_SESSION_TOKEN")
            .env_remove("AWS_REGION")
            .env_remove("AWS_DEFAULT_REGION")
            .env("AWS_PROFILE", "bedrock-e2e")
            .env("BEDROCK_GUARDRAIL_ID", "gr-e2e-99")
            .env("BEDROCK_GUARDRAIL_VERSION", "3")
            .env("BEDROCK_GUARDRAIL_TRACE", "enabled")
            .args([
                "--json",
                "--config",
                cfg_path.to_str().unwrap(),
                "run",
                "Verify full Bedrock dynamic profile + SigV4 + guardrails",
                "--workspace",
                ws.to_str().unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--provider",
                "bedrock",
                "--model",
                "us.anthropic.claude-opus-4-7-v1:0",
                "--effort",
                "high",
                "--endpoint",
                &endpoint,
                "--tools",
                "none",
                "--memory",
                "local",
                "--observer",
                "off",
            ])
            .output()
            .expect("run oms-next bedrock e2e")
    })
    .await
    .unwrap();

    assert!(
        out.status.success(),
        "oms-next bedrock e2e failed: stderr={} stdout={}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    // Only now: a program that ended early never connects, and the server would wait forever.
    server_task.await.unwrap();
    let json: Value = serde_json::from_slice(&out.stdout).expect("valid json output");
    assert_eq!(json["final_text"], "Bedrock E2E verified!");

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(all(
    feature = "provider-openai",
    feature = "tool-files",
    feature = "tool-edit"
))]
#[tokio::test]
async fn cli_run_hashline_read_and_edit_via_confined_broker() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    let dir = temp_dir("hashline-e2e");
    let ws = dir.join("proj");
    let data_dir = dir.join("data");
    let cfg_path = dir.join("config.toml");
    fs::create_dir_all(&ws).unwrap();
    let initial_src = "fn greet() {\n    println!(\"old\");\n}\n";
    fs::write(ws.join("hello.rs"), initial_src).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server_task = tokio::spawn(async move {
        for turn in 0..3_usize {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = Vec::new();
            let mut tmp = [0_u8; 8192];
            let mut content_length: Option<usize> = None;
            let mut header_end: Option<usize> = None;
            loop {
                let read_len = sock.read(&mut tmp).await.unwrap();
                if read_len == 0 {
                    break;
                }
                req_buf.extend_from_slice(&tmp[..read_len]);
                if header_end.is_none() {
                    if let Some(pos) = req_buf.windows(4).position(|win| win == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&req_buf[..pos]);
                        for line in headers.lines() {
                            if let Some((key, value)) = line.split_once(':') {
                                if key.eq_ignore_ascii_case("content-length") {
                                    content_length = value.trim().parse().ok();
                                }
                            }
                        }
                    }
                }
                if let (Some(hend), Some(clen)) = (header_end, content_length) {
                    if req_buf.len() >= hend + clen {
                        break;
                    }
                }
            }
            let body_str =
                String::from_utf8_lossy(&req_buf[header_end.unwrap_or(0)..]).into_owned();

            let sse = match turn {
                0 => {
                    let args = serde_json::json!({
                        "root_handle": "workspace",
                        "path": "hello.rs"
                    })
                    .to_string();
                    let ev_add = serde_json::json!({
                        "type": "response.output_item.added",
                        "output_index": 0,
                        "item": {
                            "type": "function_call",
                            "id": "fc_1",
                            "call_id": "call_read_1",
                            "name": "read_file",
                            "arguments": ""
                        }
                    });
                    let ev_done = serde_json::json!({
                        "type": "response.function_call_arguments.done",
                        "output_index": 0,
                        "call_id": "call_read_1",
                        "name": "read_file",
                        "arguments": args
                    });
                    let ev_comp = serde_json::json!({
                        "type": "response.completed",
                        "response": { "id": "resp_1", "status": "completed" }
                    });
                    format!(
                        "event: response.output_item.added\ndata: {ev_add}\n\nevent: response.function_call_arguments.done\ndata: {ev_done}\n\nevent: response.completed\ndata: {ev_comp}\n\n"
                    )
                }
                1 => {
                    let after_marker = body_str
                        .split_once("[hello.rs#")
                        .expect("read_file must return hashline [hello.rs#TAG] when edit is active")
                        .1;
                    let tag = after_marker
                        .get(..4)
                        .expect("hashline tag must have 4 hex chars");
                    let patch = format!(
                        "[hello.rs#{tag}]\nPUT 1*:\n+fn greet() {{\n+    println!(\"hashline-ok\");\n+}}\n"
                    );
                    let args = serde_json::json!({
                        "root_handle": "workspace",
                        "patch": patch
                    })
                    .to_string();
                    let ev_add = serde_json::json!({
                        "type": "response.output_item.added",
                        "output_index": 0,
                        "item": {
                            "type": "function_call",
                            "id": "fc_2",
                            "call_id": "call_edit_2",
                            "name": "edit",
                            "arguments": ""
                        }
                    });
                    let ev_done = serde_json::json!({
                        "type": "response.function_call_arguments.done",
                        "output_index": 0,
                        "call_id": "call_edit_2",
                        "name": "edit",
                        "arguments": args
                    });
                    let ev_comp = serde_json::json!({
                        "type": "response.completed",
                        "response": { "id": "resp_2", "status": "completed" }
                    });
                    format!(
                        "event: response.output_item.added\ndata: {ev_add}\n\nevent: response.function_call_arguments.done\ndata: {ev_done}\n\nevent: response.completed\ndata: {ev_comp}\n\n"
                    )
                }
                _ => {
                    assert!(
                        body_str.contains("Updated `hello.rs`"),
                        "edit tool summary must reach model: {body_str}"
                    );
                    let ev_delta = serde_json::json!({
                        "type": "response.output_text.delta",
                        "delta": "Hashline edit complete!"
                    });
                    let ev_comp = serde_json::json!({
                        "type": "response.completed",
                        "response": { "id": "resp_3", "status": "completed" }
                    });
                    format!(
                        "event: response.output_text.delta\ndata: {ev_delta}\n\nevent: response.completed\ndata: {ev_comp}\n\n"
                    )
                }
            };

            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            let _ = sock.shutdown().await;
        }
    });

    let endpoint = format!("http://{addr}/v1/responses");
    let bin = oms_next_bin();
    let ws_clone = ws.clone();
    let out = tokio::task::spawn_blocking(move || {
        Command::new(bin)
            .env("OPENAI_API_KEY", "sk-test-hashline-e2e")
            .args([
                "--json",
                "--config",
                cfg_path.to_str().unwrap(),
                "run",
                "Update hello.rs using hashline edit",
                "--workspace",
                ws_clone.to_str().unwrap(),
                "--data-dir",
                data_dir.to_str().unwrap(),
                "--provider",
                "openai",
                "--model",
                "gpt-5.4",
                "--endpoint",
                &endpoint,
                "--tools",
                "files,edit",
                "--auto-approve",
                "--memory",
                "local",
                "--observer",
                "off",
            ])
            .output()
            .expect("run oms-next hashline e2e")
    })
    .await
    .unwrap();

    assert!(
        out.status.success(),
        "oms-next hashline e2e failed: stderr={} stdout={}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    // Only now: a program that ended early never connects, and the server would wait forever.
    server_task.await.unwrap();
    let json: Value = serde_json::from_slice(&out.stdout).expect("valid json output");
    assert_eq!(json["final_text"], "Hashline edit complete!");
    assert_eq!(
        fs::read_to_string(ws.join("hello.rs")).unwrap(),
        "fn greet() {\n    println!(\"hashline-ok\");\n}\n"
    );

    let _ = fs::remove_dir_all(&dir);
}
