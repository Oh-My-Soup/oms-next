//! Tests of `oms-next run` against a local fake provider: tool calls without IDs, the rules of
//! the user config, and the report on lost observer events.

#![forbid(unsafe_code)]
#![allow(
    clippy::let_underscore_must_use,
    clippy::unwrap_used,
    dead_code,
    unused_imports,
    reason = "test code; which helpers are used depends on the enabled features"
)]

#[cfg(unix)]
#[path = "support/terminal.rs"]
mod terminal;
#[path = "support/user_dirs.rs"]
mod user_dirs;

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use serde_json::{Value, json};

const NOTE_TEXT: &str = "OMS-NOTE-CONTENT-4711";
const EVENT_STREAM: &str = "text/event-stream";

/// A home directory with a workspace, removed at the end of the test.
struct Home(PathBuf);

impl Home {
    fn new(config: &str) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("oms-next-rules-{}-{id}", std::process::id()));
        fs::create_dir_all(dir.join("workspace/private")).unwrap();
        fs::write(dir.join("workspace/private/note.txt"), NOTE_TEXT).unwrap();
        fs::write(dir.join("config.toml"), config).unwrap();
        Self(dir)
    }

    fn oms_next(&self, args: &[&str]) -> Output {
        self.oms_next_with_env(&[], args)
    }

    fn oms_next_with_env(&self, env: &[(&str, &str)], args: &[&str]) -> Output {
        user_dirs::set_home(&mut Command::new(env!("CARGO_BIN_EXE_oms-next")), &self.0)
            .env_remove("OMS_OBSERVER_WS_URL")
            .env_remove("OLLAMA_API_KEY")
            .env("OPENAI_API_KEY", "sk-test-run-rules-0123456789")
            .env("GEMINI_API_KEY", "test-run-rules-0123456789")
            .env_remove("AWS_BEARER_TOKEN_BEDROCK")
            .env_remove("AWS_PROFILE")
            .envs(env.iter().copied())
            .arg("--config")
            .arg(self.0.join("config.toml"))
            .arg("--json")
            .args(args)
            .output()
            .unwrap()
    }

    /// Run one turn with file tools.
    fn run(&self, provider: &str, endpoint: &str, extra: &[&str]) -> Output {
        self.run_with_tools("files", provider, endpoint, extra)
    }

    fn run_with_tools(
        &self,
        tools: &str,
        provider: &str,
        endpoint: &str,
        extra: &[&str],
    ) -> Output {
        let workspace = self.0.join("workspace");
        let model = if provider == "google" {
            "gemini-2.5-pro"
        } else {
            "mock-model"
        };
        let mut args = vec![
            "run",
            "Read the note",
            "--workspace",
            workspace.to_str().unwrap(),
            "--provider",
            provider,
            "--model",
            model,
            "--endpoint",
            endpoint,
            "--tools",
            tools,
            "--memory",
            "off",
        ];
        args.extend_from_slice(extra);
        self.oms_next(&args)
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Answer one request with each body, and return the base URL. The thread returns the requests
/// with their headers.
fn serve(content_type: &'static str, bodies: Vec<String>) -> (String, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut requests = Vec::new();
        for body in bodies {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut content_length = 0;
            let mut head = String::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = value.trim().parse().unwrap();
                    }
                }
                head.push_str(&line);
            }
            let mut request = vec![0u8; content_length];
            reader.read_exact(&mut request).unwrap();
            requests.push(head + &String::from_utf8(request).unwrap());
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        requests
    });
    (base_url, server)
}

fn succeeded(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn read_note_arguments() -> Value {
    json!({ "root_handle": "workspace", "path": "private/note.txt" })
}

/// The model reads the note, then answers "done".
fn openai_bodies() -> Vec<String> {
    openai_call_bodies("read_file", &read_note_arguments())
}

/// The model calls one tool, then answers "done".
fn openai_call_bodies(tool: &str, arguments: &Value) -> Vec<String> {
    let chunk = |delta: Value, finish: Value| {
        json!({
            "id": "chatcmpl_1",
            "object": "chat.completion.chunk",
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }]
        })
    };
    let call = json!({
        "role": "assistant",
        "tool_calls": [{
            "index": 0,
            "id": "call_1",
            "type": "function",
            "function": {
                "name": tool,
                "arguments": arguments.to_string()
            }
        }]
    });
    let text = json!({ "role": "assistant", "content": "done" });
    [(call, "tool_calls"), (text, "stop")]
        .into_iter()
        .map(|(delta, finish)| {
            format!(
                "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                chunk(delta, Value::Null),
                chunk(json!({}), json!(finish))
            )
        })
        .collect()
}

#[cfg(all(feature = "provider-google", feature = "tool-files"))]
#[test]
fn a_google_call_without_an_id_runs() {
    let body = |part: Value| {
        let chunk = json!({
            "responseId": "gem_1",
            "candidates": [{
                "content": { "role": "model", "parts": [part] },
                "finishReason": "STOP"
            }],
            "usageMetadata": {
                "promptTokenCount": 4, "candidatesTokenCount": 4, "totalTokenCount": 8
            }
        });
        format!("data: {chunk}\n\n")
    };
    let call = json!({
        "functionCall": { "name": "read_file", "args": read_note_arguments() }
    });
    let (url, server) = serve(
        EVENT_STREAM,
        vec![body(call), body(json!({ "text": "done" }))],
    );

    let home = Home::new("");
    let output = home.run("google", &format!("{url}/v1beta"), &["--observer", "off"]);
    assert_eq!(succeeded(&output)["final_text"], "done");
    let requests = server.join().unwrap();
    assert!(requests[1].contains(NOTE_TEXT), "{}", requests[1]);
}

#[cfg(all(feature = "provider-ollama", feature = "tool-files"))]
#[test]
fn an_ollama_call_without_an_id_runs() {
    let body = |message: Value| {
        let line = json!({ "model": "mock-model", "message": message, "done": false });
        let end = json!({
            "model": "mock-model",
            "message": { "role": "assistant", "content": "" },
            "done": true, "done_reason": "stop", "prompt_eval_count": 4, "eval_count": 4
        });
        format!("{line}\n{end}\n")
    };
    let call = json!({
        "role": "assistant",
        "content": "",
        "tool_calls": [{
            "function": { "name": "read_file", "arguments": read_note_arguments() }
        }]
    });
    let text = json!({ "role": "assistant", "content": "done" });
    let (url, server) = serve("application/x-ndjson", vec![body(call), body(text)]);

    let home = Home::new("");
    let output = home.run("ollama", &url, &["--observer", "off"]);
    assert_eq!(succeeded(&output)["final_text"], "done");
    let requests = server.join().unwrap();
    assert!(requests[1].contains(NOTE_TEXT), "{}", requests[1]);
}

/// The mode `yolo` in the config, and the option for one run.
const YOLO: [(&str, &[&str]); 2] = [
    ("approval_mode = \"yolo\"\n", &["--observer", "off"]),
    ("", &["--observer", "off", "--yolo"]),
];

#[cfg(all(feature = "provider-openai", feature = "tool-files"))]
#[test]
fn rules_of_the_config_hold_with_yolo() {
    for (rules, may_read) in [
        ("", true),
        ("restricted_paths = [\"other\"]\n", true),
        ("denied_tools = [\"list_dir\"]\n", true),
        ("denied_tools = [\"read_file\"]\n", false),
        // `run` has nobody to ask, so a restricted path is refused.
        ("restricted_paths = [\"private\"]\n", false),
    ] {
        for (mode, options) in YOLO {
            let config = format!("{mode}{rules}");
            let (url, server) = serve(EVENT_STREAM, openai_bodies());
            let home = Home::new(&config);
            let output = home.run("openai", &format!("{url}/v1/chat/completions"), options);
            assert_eq!(succeeded(&output)["final_text"], "done", "{config}");
            let requests = server.join().unwrap();
            assert_eq!(requests[1].contains(NOTE_TEXT), may_read, "{config}");
        }
    }
}

/// `run` has nobody to ask, so it refuses a call that needs an answer. The shell of the test has
/// no sandbox, which not every computer has.
#[cfg(all(
    unix,
    feature = "provider-openai",
    feature = "tool-files",
    feature = "tool-shell"
))]
#[test]
fn the_config_and_the_options_choose_which_calls_of_a_run_are_refused() {
    for (mode, option, may_read, may_write, has_note) in [
        ("default", None, true, false, false),
        ("default", Some("--yolo"), true, true, false),
        ("prompt-all", None, false, false, false),
        ("prompt-all", Some("--yolo"), true, true, false),
        ("yolo", None, true, true, true),
        ("yolo", Some("--auto-approve"), true, true, false),
    ] {
        let home = Home::new(&format!(
            "approval_mode = \"{mode}\"\nshell_sandbox = \"off\"\n"
        ));
        let run = |tool: &str, arguments: &Value| {
            let (url, server) = serve(EVENT_STREAM, openai_call_bodies(tool, arguments));
            let mut options = vec!["--observer", "off"];
            options.extend(option);
            let output = home.run_with_tools(
                "files,shell",
                "openai",
                &format!("{url}/v1/chat/completions"),
                &options,
            );
            assert_eq!(
                succeeded(&output)["final_text"],
                "done",
                "{mode} {option:?}"
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                stderr.contains("The config has `approval_mode = \"yolo\"`"),
                has_note,
                "{mode} {option:?}: {stderr}"
            );
            server.join().unwrap().remove(1)
        };
        let told = run("read_file", &read_note_arguments());
        assert_eq!(told.contains(NOTE_TEXT), may_read, "{mode} {option:?}");
        let told = run("shell", &json!({ "command": "echo x > written" }));
        let was_written = home.0.join("workspace/written").exists();
        assert_eq!(was_written, may_write, "{mode} {option:?}: {told}");
    }
}

#[cfg(all(feature = "provider-openai", feature = "tool-files"))]
#[test]
fn file_tools_never_get_the_home_directory() {
    let arguments = json!({ "root_handle": "workspace", "path": "workspace/private/note.txt" });
    let (url, server) = serve(EVENT_STREAM, openai_call_bodies("read_file", &arguments));
    let home = Home::new("");
    let output = home.oms_next(&[
        "run",
        "Read the note",
        "--workspace",
        home.0.to_str().unwrap(),
        "--provider",
        "openai",
        "--model",
        "mock-model",
        "--endpoint",
        &format!("{url}/v1/chat/completions"),
        "--tools",
        "files",
        "--memory",
        "off",
        "--observer",
        "off",
        "--yolo",
    ]);
    succeeded(&output);
    assert!(!server.join().unwrap()[1].contains(NOTE_TEXT));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Skipped `files`"), "{stderr}");
}

/// Let every user of the computer write to `dir` and to what is created in it later, as folders in
/// the root of a drive do.
#[cfg(windows)]
fn open_to_all_users(dir: &Path) {
    let output = Command::new("icacls.exe")
        .arg(dir)
        .args(["/grant", "*S-1-5-11:(OI)(CI)M"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

/// A folder that every user can write to gives its rules to new folders. The data directory must
/// not take them over, because `oms-next` would then refuse it.
#[cfg(all(windows, feature = "provider-openai", feature = "tool-files"))]
#[test]
fn a_new_data_directory_is_private_in_an_open_folder() {
    let home = Home::new("");
    open_to_all_users(&home.0);
    let data_dir = home.0.join("new-data");
    let (url, server) = serve(EVENT_STREAM, openai_bodies());
    let output = home.run(
        "openai",
        &format!("{url}/v1/chat/completions"),
        &[
            "--observer",
            "off",
            "--data-dir",
            data_dir.to_str().unwrap(),
        ],
    );
    succeeded(&output);
    server.join().unwrap();
}

#[cfg(all(feature = "provider-openai", feature = "tool-files"))]
#[test]
fn a_denied_tool_is_refused_with_auto_approve_too() {
    let (url, server) = serve(EVENT_STREAM, openai_bodies());
    let home = Home::new("denied_tools = [\"read_file\"]\n");
    let output = home.run(
        "openai",
        &format!("{url}/v1/chat/completions"),
        &["--observer", "off", "--auto-approve"],
    );
    succeeded(&output);
    assert!(!server.join().unwrap()[1].contains(NOTE_TEXT));
}

#[cfg(all(
    feature = "provider-openai",
    feature = "tool-files",
    feature = "observer-observational"
))]
#[test]
fn lost_observer_events_are_reported_at_exit_and_by_doctor() {
    let (url, server) = serve(EVENT_STREAM, openai_bodies());
    // Nothing listens on this address.
    let home = Home::new("observer_ws_url = \"ws://127.0.0.1:1\"\n");
    let output = home.run(
        "openai",
        &format!("{url}/v1/chat/completions"),
        &["--observer", "observational"],
    );
    let session_id = succeeded(&output)["session_id"].clone();
    server.join().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("note: Trajectory observer: "), "{stderr}");

    let workspace = home.0.join("workspace");
    let doctor = home.oms_next(&["doctor", "--workspace", workspace.to_str().unwrap()]);
    let losses = succeeded(&doctor)["observer"]["last_session_losses"].clone();
    assert_eq!(losses["session_id"], session_id);
    assert_ne!(losses["unacknowledged"], 0, "{losses}");
}

#[cfg(all(feature = "provider-openai", feature = "tool-files"))]
#[test]
fn a_catalog_model_keeps_the_key_of_its_provider() {
    let home = Home::new("");
    let agent_dir = home.0.join(".oms/agent");
    fs::create_dir_all(&agent_dir).unwrap();
    // `ultra` is not a known effort, and both providers have the same model.
    let provider = |name: &str| {
        format!(
            "  {name}:\n    baseUrl: https://{name}.example.com/v1\n    api: openai-completions\n    apiKey: \"sk-{name}-0123456789\"\n    models:\n      - id: shared\n        reasoning: true\n        thinking:\n          efforts: [low, ultra]\n"
        )
    };
    fs::write(
        agent_dir.join("models.yml"),
        format!("providers:\n{}{}", provider("alpha"), provider("beta")),
    )
    .unwrap();

    let (url, server) = serve(EVENT_STREAM, openai_bodies());
    let workspace = home.0.join("workspace");
    let output = home.oms_next(&[
        "run",
        "Read the note",
        "--workspace",
        workspace.to_str().unwrap(),
        "--provider",
        "oms-catalog",
        "--model",
        "beta/shared",
        "--endpoint",
        &format!("{url}/v1/chat/completions"),
        "--tools",
        "files",
        "--memory",
        "off",
        "--observer",
        "off",
    ]);
    succeeded(&output);
    for request in server.join().unwrap() {
        assert!(request.contains("sk-beta-0123456789"), "{request}");
        assert!(!request.contains("sk-alpha"), "{request}");
    }
}

/// The ARN has a slash, which is encoded in the path of the request.
#[cfg(feature = "provider-bedrock")]
#[test]
fn a_bedrock_model_arn_reaches_the_server_with_both_kinds_of_credentials() {
    let bearer = [("AWS_BEARER_TOKEN_BEDROCK", "bedrock-test-token-0123456789")];
    let sigv4 = [
        ("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE"),
        (
            "AWS_SECRET_ACCESS_KEY",
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
        ),
    ];
    for credentials in [bearer.as_slice(), sigv4.as_slice()] {
        let (url, server) = serve("application/json", vec!["{}".to_owned()]);
        let home = Home::new("");
        let workspace = home.0.join("workspace");
        let output = home.oms_next_with_env(
            credentials,
            &[
                "run",
                "hello",
                "--workspace",
                workspace.to_str().unwrap(),
                "--provider",
                "bedrock",
                "--model",
                "arn:aws:bedrock:us-east-1:123456789012:application-inference-profile/abc",
                "--endpoint",
                &url,
                "--tools",
                "none",
                "--memory",
                "off",
                "--observer",
                "off",
            ],
        );
        // Ends the server if no request came.
        drop(TcpStream::connect(url.trim_start_matches("http://")));
        let requests = server.join().unwrap();
        assert!(
            requests[0].contains("application-inference-profile%2Fabc/converse"),
            "{} {}",
            requests[0],
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// Let the model call one tool that is enabled on its own, and return what it is told.
#[cfg(feature = "provider-openai")]
fn told_after_call(home: &Home, tools: &str, tool: &str, arguments: &Value) -> String {
    let (url, server) = serve(EVENT_STREAM, openai_call_bodies(tool, arguments));
    let output = home.run_with_tools(
        tools,
        "openai",
        &format!("{url}/v1/chat/completions"),
        &["--observer", "off", "--auto-approve"],
    );
    assert_eq!(succeeded(&output)["final_text"], "done");
    server.join().unwrap().remove(1)
}

/// The programs are shell commands, which Windows has no shell for.
#[cfg(all(
    unix,
    feature = "provider-openai",
    feature = "tool-lsp",
    feature = "tool-dap"
))]
#[test]
fn an_unconfined_server_or_adapter_does_not_start_if_nobody_is_asked() {
    for (tools, tool, arguments, notice) in [
        (
            "lsp",
            "lsp",
            json!({ "op": "hover", "file": "a.rs", "line": 0 }),
            "Skipped the language server `sh`",
        ),
        (
            "dap",
            "debug",
            json!({ "action": "launch", "program": "a.rs" }),
            "Skipped the debug adapter `mine`",
        ),
    ] {
        let auto_approve: (&str, &[&str]) = ("", &["--observer", "off", "--auto-approve"]);
        for (mode, options) in YOLO.into_iter().chain([auto_approve]) {
            let home = Home::new("");
            let marker = home.0.join("workspace/started");
            let entry = format!(
                "command = \"sh\"\nargs = [\"-c\", \"echo x > '{}'\"]\nconfined = false\n",
                marker.display()
            );
            fs::write(
                home.0.join("config.toml"),
                format!(
                    "{mode}[[language_servers]]\n{entry}[[debug_adapters]]\nname = \"mine\"\n{entry}"
                ),
            )
            .unwrap();
            fs::write(home.0.join("workspace/a.rs"), "").unwrap();
            let (url, server) = serve(EVENT_STREAM, openai_call_bodies(tool, &arguments));
            let output = home.run_with_tools(
                tools,
                "openai",
                &format!("{url}/v1/chat/completions"),
                options,
            );
            succeeded(&output);
            server.join().unwrap();
            assert!(!marker.exists(), "{tool} {mode}{options:?}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains(notice), "{stderr}");
        }
    }
}

#[cfg(all(feature = "provider-openai", feature = "tool-ssh"))]
#[test]
fn ssh_reaches_only_listed_hosts_if_nobody_is_asked() {
    // Nothing listens on this port.
    let connect = json!({ "op": "connect", "host": "127.0.0.1:1" });
    let refused = told_after_call(&Home::new(""), "ssh", "ssh", &connect);
    assert!(
        refused.contains("not one of the allowed SSH hosts"),
        "{refused}"
    );
    let home = Home::new("ssh_hosts = [\"127.0.0.1:1\"]\n");
    let tried = told_after_call(&home, "ssh", "ssh", &connect);
    // The host is allowed now, but nobody has checked its key.
    assert!(tried.contains("UnknownHostKey"), "{tried}");
}

/// Run the installer with a `cargo` that does nothing. Windows has `install.ps1` instead.
#[cfg(unix)]
#[test]
fn the_installer_keeps_the_tool_rules_of_the_old_config() {
    use std::os::unix::fs::PermissionsExt as _;

    let home = Home::new("");
    let bin_dir = home.0.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let cargo = bin_dir.join("cargo");
    fs::write(&cargo, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
    let config_path = home.0.join(".config/oms-next/config.toml");
    fs::create_dir_all(config_path.parent().unwrap()).unwrap();
    let install = || {
        let output = Command::new("bash")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/install.sh"))
            .args(["--minimal", "--yes"])
            .env("HOME", &home.0)
            // `oms-next` ignores a relative path too.
            .env("XDG_CONFIG_HOME", "relative")
            .current_dir(&home.0)
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    bin_dir.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        oms_next::config::OmsNextConfig::load_from_path(&config_path).unwrap()
    };

    for rules in [
        "denied_tools = [\"ssh\",\n  \"browser\"]\n",
        "denied_tools = [ # a ] here\n  \"ssh\",\n  'browser', # and ]\n]\n",
        "denied_tools = [\"ssh\", \"browser\"] # both\n",
    ] {
        let old = format!(
            "{rules}theme = \"light\"\nrestricted_paths = [\"a]b\",\n\"c\\\"[\"]\nssh_hosts = [\"h\"]\nsource_dir = \"/old\"\napproval_mode = \"prompt-all\"\n\
             [[language_servers]]\ncommand = \"a\"\nconfined = false\n[other]\nx = 1\n\
             [[language_servers]]\ncommand = \"b\"\n[[debug_adapters]]\nname = \"d\"\ncommand = \"c\"\nargs = [\n\"[x]\"]\n"
        );
        fs::write(&config_path, &old).unwrap();
        // The second run reads what the first one wrote.
        for config in [install(), install()] {
            assert_eq!(config.denied_tools, ["ssh", "browser"], "{old}");
            assert_eq!(config.restricted_paths, ["a]b", "c\"["], "{old}");
            assert_eq!(config.theme, "dark", "{old}");
            assert_eq!(config.ssh_hosts, ["h"], "{old}");
            assert_eq!(config.approval_mode.as_str(), "prompt-all", "{old}");
            let commands: Vec<_> = config
                .language_servers
                .iter()
                .map(|server| (server.command.as_str(), server.confined))
                .collect();
            assert_eq!(commands, [("a", false), ("b", true)], "{old}");
            assert_eq!(config.debug_adapters[0].args, ["[x]"], "{old}");
        }
    }
}

/// Run the installer up to the build. Windows PowerShell is part of every Windows.
#[cfg(windows)]
#[test]
fn the_windows_installer_runs_in_windows_powershell() {
    // Wine has a `powershell.exe` that does nothing.
    if Path::new(r"C:\windows\system32\winecfg.exe").exists() {
        eprintln!("skipped: Wine has no PowerShell");
        return;
    }
    let home = Home::new("");
    let mut command = Command::new("powershell.exe");
    let output = user_dirs::set_home(&mut command, &home.0)
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), r"\install.ps1"))
        .args(["-Preset", "anthropic", "-NonInteractive", "-DryRun"])
        // Without a home directory, Cargo is found through this.
        .env("CARGO_HOME", std::env::home_dir().unwrap().join(".cargo"))
        .output()
        .expect("run Windows PowerShell");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let modules = "frontend-tui,provider-anthropic,tool-files,tool-shell";
    assert!(stdout.contains(modules), "{stdout}");
    let config = user_dirs::config_path(&home.0);
    assert!(stdout.contains(config.to_str().unwrap()), "{stdout}");
    assert!(!config.exists());
}

/// Type a prompt, press `Esc` while the provider does not answer, and quit. Windows has another
/// kind of pseudoterminal, which the test code does not support.
#[cfg(all(unix, feature = "provider-openai", feature = "frontend-tui"))]
#[test]
fn esc_cancels_the_running_turn_in_the_terminal_ui() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let (request_tx, request_rx) = mpsc::channel();
    // The connection stays open without an answer until the test ends.
    thread::spawn(move || request_tx.send(listener.accept().unwrap()));

    let home = Home::new("");
    let mut command = Command::new(env!("CARGO_BIN_EXE_oms-next"));
    user_dirs::set_home(&mut command, &home.0)
        .env("OPENAI_API_KEY", "sk-test-esc-0123456789")
        .arg("--config")
        .arg(home.0.join("config.toml"))
        .args(["tui", "--workspace"])
        .arg(home.0.join("workspace"))
        .args(["--provider", "openai", "--model", "mock-model"])
        .args(["--endpoint", &endpoint, "--tools", "none"])
        .args(["--memory", "off", "--observer", "off"]);
    let mut ui = terminal::TerminalProgram::start(command);
    ui.wait_for("the UI starts", |output| {
        terminal::contains(output, "mock-model")
    });
    ui.send(b"hello\r");
    let connection = request_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("the request arrives");
    // Before this text is shown, the key does nothing.
    ui.wait_for("the turn can be cancelled", |output| {
        terminal::contains(output, "esc to cancel")
    });
    ui.send(b"\x1b");
    ui.wait_for("the turn is cancelled", |output| {
        String::from_utf8_lossy(output)
            .to_lowercase()
            .contains("cancelled")
    });
    ui.send(b"\x03");
    assert!(ui.finish().0.success());
    drop(connection);
}

/// The mode `yolo` still asks for a restricted path, and the prompt takes the keys away from the
/// settings that are open (R16).
#[cfg(all(
    unix,
    feature = "provider-openai",
    feature = "frontend-tui",
    feature = "tool-files"
))]
#[test]
fn an_approval_comes_before_the_open_settings_also_with_yolo() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let (asked_tx, asked_rx) = mpsc::channel();
    let (answer_tx, answer_rx) = mpsc::channel::<String>();
    // The model answers when the test says so.
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let request = read_request(&stream);
            if asked_tx.send(request).is_err() {
                return;
            }
            let Ok(body) = answer_rx.recv() else {
                return;
            };
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: {EVENT_STREAM}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    let asked = || {
        asked_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("the request arrives")
    };

    let home = Home::new("approval_mode = \"yolo\"\nrestricted_paths = [\"private\"]\n");
    let mut command = Command::new(env!("CARGO_BIN_EXE_oms-next"));
    user_dirs::set_home(&mut command, &home.0)
        .env("OPENAI_API_KEY", "sk-test-r16-0123456789")
        .arg("--config")
        .arg(home.0.join("config.toml"))
        .arg("--workspace")
        .arg(home.0.join("workspace"))
        .args(["--provider", "openai", "--model", "mock-model"])
        .args(["--endpoint", &endpoint, "--tools", "files"])
        .args(["--memory", "off", "--observer", "off"]);
    let mut ui = terminal::TerminalProgram::start(command);
    ui.wait_for("the mode is shown", |output| {
        terminal::contains(output, "YOLO")
    });
    ui.send(b"Read the note\r");
    asked();
    ui.send(b"/settings\r");
    ui.wait_for("the settings are open", |output| {
        terminal::contains(output, "Filter:")
    });

    let mut bodies = openai_bodies().into_iter();
    answer_tx.send(bodies.next().unwrap()).unwrap();
    ui.wait_for("the approval is shown", |output| {
        terminal::contains(output, "private/note.txt")
    });
    // The keys of the settings. The first one that counts for the prompt is `y`, half a second
    // after the others.
    ui.send(b"\x1b[C\x1b[C");
    thread::sleep(Duration::from_millis(1_000));
    ui.send(b"y");
    let second = asked();
    assert!(second.contains(NOTE_TEXT), "{second}");
    answer_tx.send(bodies.next().unwrap()).unwrap();
    ui.send(b"\x03");
    assert!(ui.finish().0.success());
    // None of the keys went through to the settings behind the prompt.
    let config = fs::read_to_string(home.0.join("config.toml")).unwrap();
    assert!(config.starts_with("approval_mode = \"yolo\"\n"), "{config}");
}

fn read_request(stream: &TcpStream) -> String {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut content_length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap();
            }
        }
    }
    let mut request = vec![0; content_length];
    reader.read_exact(&mut request).unwrap();
    String::from_utf8(request).unwrap()
}
