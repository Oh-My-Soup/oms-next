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

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
    thread::{self, JoinHandle},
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
        Command::new(env!("CARGO_BIN_EXE_oms-next"))
            .env("HOME", &self.0)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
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

#[cfg(all(feature = "provider-openai", feature = "tool-files"))]
#[test]
fn rules_of_the_config_hold_with_yolo() {
    for (config, may_read) in [
        ("", true),
        ("restricted_paths = [\"other\"]\n", true),
        ("denied_tools = [\"list_dir\"]\n", true),
        ("denied_tools = [\"read_file\"]\n", false),
        // `run` has nobody to ask, so a restricted path is refused.
        ("restricted_paths = [\"private\"]\n", false),
    ] {
        let (url, server) = serve(EVENT_STREAM, openai_bodies());
        let home = Home::new(config);
        let output = home.run(
            "openai",
            &format!("{url}/v1/chat/completions"),
            &["--observer", "off", "--yolo"],
        );
        assert_eq!(succeeded(&output)["final_text"], "done", "{config}");
        let requests = server.join().unwrap();
        assert_eq!(requests[1].contains(NOTE_TEXT), may_read, "{config}");
    }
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

#[cfg(all(
    feature = "provider-openai",
    feature = "tool-lsp",
    feature = "tool-dap"
))]
#[test]
fn a_configured_language_server_and_debug_adapter_start() {
    for (tools, tool, arguments) in [
        (
            "lsp",
            "lsp",
            json!({ "op": "hover", "file": "a.rs", "line": 0 }),
        ),
        (
            "dap",
            "debug",
            json!({ "action": "launch", "program": "a.rs" }),
        ),
    ] {
        for confined in [false, true] {
            let home = Home::new("");
            let marker = home.0.join("workspace/started");
            let entry = format!(
                "command = \"sh\"\nargs = [\"-c\", \"echo x > '{}'\"]\nconfined = {confined}\n",
                marker.display()
            );
            fs::write(
                home.0.join("config.toml"),
                format!("[[language_servers]]\n{entry}[[debug_adapters]]\nname = \"sh\"\n{entry}"),
            )
            .unwrap();
            fs::write(home.0.join("workspace/a.rs"), "").unwrap();
            let told = told_after_call(&home, tools, tool, &arguments);
            assert_eq!(marker.exists(), !confined, "{tool} {confined}: {told}");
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
    assert!(tried.contains("sent no usable host key"), "{tried}");
}

/// Run the installer with a `cargo` that does nothing.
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
            .env_remove("XDG_CONFIG_HOME")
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
            "{rules}theme = \"light\"\nrestricted_paths = [\"a]b\",\n\"c\\\"[\"]\nssh_hosts = [\"h\"]\nsource_dir = \"/old\"\n\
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

/// Type a prompt, press `Esc` while the provider does not answer, and quit.
#[cfg(all(feature = "provider-openai", feature = "frontend-tui"))]
#[test]
fn esc_cancels_the_running_turn_in_the_terminal_ui() {
    const SCRIPT: &str = r#"
import fcntl, os, pty, select, socket, struct, subprocess, sys, termios, threading, time

bin_path, config, workspace, home = sys.argv[1:5]
listener = socket.create_server(("127.0.0.1", 0))
port = listener.getsockname()[1]
connections = []
threading.Thread(
    target=lambda: connections.append(listener.accept()[0]), daemon=True
).start()

master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 36, 120, 0, 0))
env = os.environ.copy()
env.update(TERM="xterm-256color", HOME=home, OPENAI_API_KEY="sk-test-esc-0123456789")
env.pop("XDG_DATA_HOME", None)
proc = subprocess.Popen(
    [bin_path, "--config", config, "tui", "--workspace", workspace,
     "--provider", "openai", "--model", "mock-model",
     "--endpoint", f"http://127.0.0.1:{port}/v1/chat/completions",
     "--tools", "none", "--memory", "off", "--observer", "off"],
    stdin=slave, stdout=slave, stderr=slave, env=env, close_fds=True,
)
os.close(slave)
buf = bytearray()

def wait_for(what, done, key=None):
    deadline = time.time() + 20
    pressed = 0
    while not done():
        if key and time.time() - pressed > 0.3:
            os.write(master, key)
            pressed = time.time()
        assert time.time() < deadline, f"timed out: {what}\n{bytes(buf)!r}"
        assert proc.poll() is None, f"oms-next ended: {bytes(buf)!r}"
        if select.select([master], [], [], 0.05)[0]:
            buf.extend(os.read(master, 65536))

wait_for("the UI starts", lambda: b"mock-model" in buf)
os.write(master, b"hello\r")
wait_for("the request arrives", lambda: connections)
# The key does nothing until the UI has shown the start of the turn.
wait_for("the turn is cancelled", lambda: b"cancelled" in buf.lower(), key=b"\x1b")
os.write(master, b"\x03")
assert proc.wait(timeout=20) == 0
"#;

    let home = Home::new("");
    let output = Command::new("python3")
        .args(["-c", SCRIPT])
        .arg(env!("CARGO_BIN_EXE_oms-next"))
        .arg(home.0.join("config.toml"))
        .arg(home.0.join("workspace"))
        .arg(&home.0)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
