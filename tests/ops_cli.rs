//! Tests of the `run` and `store` commands that run the built `oms-next` binary.

#![forbid(unsafe_code)]
#![allow(
    clippy::expect_used,
    clippy::let_underscore_must_use,
    clippy::unwrap_used,
    reason = "test code"
)]

#[path = "support/user_dirs.rs"]
mod user_dirs;

use std::{
    ffi::OsStr,
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

use serde_json::Value;

use self::user_dirs::set_home;

/// A directory that is removed at the end of the test.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("oms-next-ops-{}-{id}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn oms_next<I: IntoIterator<Item = S>, S: AsRef<OsStr>>(home: &Path, args: I) -> Output {
    set_home(&mut Command::new(env!("CARGO_BIN_EXE_oms-next")), home)
        .env("OPENAI_API_KEY", "sk-test-ops-cli-0123456789")
        .args(args)
        .output()
        .expect("run oms-next")
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "oms-next failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn publish_dev(dir: &TempDir, module_id: &str) -> Output {
    let file_name = module_id.replace('/', "-");
    let manifest = dir.path(&format!("{file_name}.toml"));
    let binary = dir.path(&file_name);
    fs::write(
        &manifest,
        format!(
            r#"manifest_schema_version = "0.1.0"
module_id = "{module_id}"
publisher_id = "oms-dev"
module_package_version = "0.1.0"
rust_sdk_version = "0.1.0"
target_triple = "x86_64-unknown-linux-gnu"
transport = "native_rpc_stdio"
trust_class = "confined_native"
entrypoint = "bin/tool"

[[interfaces]]
slot = "tool"
version_range = "^0.1.0"
protocol_range = "^0.1.0"
negotiated_features = []
"#
        ),
    )
    .unwrap();
    // The start of an executable of this system. It does not run, but its format is right.
    let mut content = Vec::new();
    fs::File::open(std::env::current_exe().unwrap())
        .unwrap()
        .take(4096)
        .read_to_end(&mut content)
        .unwrap();
    content.extend_from_slice(module_id.as_bytes());
    fs::write(&binary, content).unwrap();
    oms_next(
        &dir.0,
        [
            OsStr::new("--json"),
            OsStr::new("store"),
            OsStr::new("publish-dev"),
            OsStr::new("--trust-root"),
            OsStr::new("test-store"),
            OsStr::new("--store-dir"),
            dir.path("store").as_os_str(),
            OsStr::new("--key-file"),
            dir.path("store.key").as_os_str(),
            OsStr::new("--manifest"),
            manifest.as_os_str(),
            OsStr::new("--binary"),
            binary.as_os_str(),
        ],
    )
}

fn init_dev(dir: &TempDir) {
    let init = oms_next(
        &dir.0,
        [
            OsStr::new("store"),
            OsStr::new("init-dev"),
            OsStr::new("--trust-root"),
            OsStr::new("test-store"),
            OsStr::new("--store-dir"),
            dir.path("store").as_os_str(),
            OsStr::new("--key-out"),
            dir.path("store.key").as_os_str(),
            OsStr::new("--pubkey-out"),
            dir.path("store.pub").as_os_str(),
        ],
    );
    assert_success(&init);
}

#[test]
fn revoke_withdraws_a_grant_once() {
    let dir = TempDir::new();
    init_dev(&dir);
    assert_success(&publish_dev(&dir, "oms/first"));
    let data_dir = dir.path("data");
    let module_args = |command: &'static str| {
        [
            OsStr::new("--json"),
            OsStr::new("store"),
            OsStr::new(command),
            OsStr::new("--module"),
            OsStr::new("oms/first"),
            OsStr::new("--context"),
            OsStr::new("user"),
            OsStr::new("--data-dir"),
            data_dir.as_os_str(),
        ]
    };
    let store_dir = dir.path("store");
    let pubkey = fs::read_to_string(dir.path("store.pub")).unwrap();
    let grant = oms_next(
        &dir.0,
        module_args("grant").into_iter().chain([
            OsStr::new("--trust-root"),
            OsStr::new("test-store"),
            OsStr::new("--store-root"),
            store_dir.as_os_str(),
            OsStr::new("--pubkey"),
            OsStr::new(pubkey.trim()),
        ]),
    );
    assert_success(&grant);

    let revoked = oms_next(&dir.0, module_args("revoke"));
    assert_success(&revoked);
    let summary: Value = serde_json::from_slice(&revoked.stdout).unwrap();
    assert_eq!(summary["revoked_grants"].as_array().unwrap().len(), 1);

    let again = oms_next(&dir.0, module_args("revoke"));
    assert!(!again.status.success());
    let stderr = String::from_utf8_lossy(&again.stderr).into_owned();
    assert!(stderr.contains("no active grant"), "{stderr}");
}

#[test]
fn publish_dev_refuses_a_store_with_only_one_index_file() {
    let dir = TempDir::new();
    init_dev(&dir);
    assert_success(&publish_dev(&dir, "oms/first"));

    let index_path = dir.path("store/store-index.json");
    let sig_path = dir.path("store/store-index.sig");
    let index = fs::read(&index_path).unwrap();
    let signature = fs::read(&sig_path).unwrap();

    fs::remove_file(&sig_path).unwrap();
    assert!(!publish_dev(&dir, "oms/second").status.success());
    assert_eq!(fs::read(&index_path).unwrap(), index);
    assert!(!sig_path.exists());

    fs::write(&sig_path, &signature).unwrap();
    fs::remove_file(&index_path).unwrap();
    assert!(!publish_dev(&dir, "oms/second").status.success());
    assert!(!index_path.exists());

    fs::write(&index_path, &index).unwrap();
    let published = publish_dev(&dir, "oms/second");
    assert_success(&published);
    let summary: Value = serde_json::from_slice(&published.stdout).unwrap();
    assert_eq!(summary["total_targets_in_index"], 2);
}

#[test]
fn errors_are_printed_without_control_sequences() {
    let dir = TempDir::new();
    let config = dir.path("config.toml");
    fs::write(&config, "theme = \u{1b}]52;c;eA==\u{7}\u{9b}2J").unwrap();
    let config = config.to_str().unwrap();
    for json_output in [false, true] {
        let mut args = vec!["--config", config, "tools"];
        if json_output {
            args.push("--json");
        }
        let output = oms_next(&dir.0, args);
        assert_eq!(output.status.code(), Some(1));
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("failed parsing config"), "{stderr:?}");
        assert!(
            !stderr.contains(['\u{1b}', '\u{7}', '\u{9b}']),
            "{stderr:?}"
        );
    }
}

/// The home directory holds provider keys, and tools can read the whole workspace.
#[test]
fn a_workspace_around_the_home_directory_is_refused() {
    let dir = TempDir::new();
    let outside = TempDir::new();
    let home = dir.path("home");
    fs::create_dir_all(&home).unwrap();
    let refused = oms_next(
        &home,
        [
            OsStr::new("memory"),
            OsStr::new("status"),
            OsStr::new("--workspace"),
            dir.0.as_os_str(),
            OsStr::new("--data-dir"),
            outside.path("data").as_os_str(),
        ],
    );
    assert_eq!(refused.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("contains the home directory"), "{stderr}");
}

/// The issues are in the workspace, so a stranger can have written them.
#[cfg(feature = "tool-board")]
#[test]
fn beads_are_printed_without_control_sequences() {
    let dir = TempDir::new();
    let workspace = dir.path("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let beads = |args: &[&str]| {
        let output = oms_next(
            &dir.0,
            ["beads", "--workspace", workspace.to_str().unwrap()]
                .iter()
                .chain(args),
        );
        assert_success(&output);
        String::from_utf8(output.stdout).unwrap()
    };
    let title = "first\u{1b}]52;c;eA==\u{7} issue";
    for stdout in [beads(&["add", title]), beads(&["list"]), beads(&["ready"])] {
        assert!(stdout.contains("first issue"), "{stdout:?}");
        assert!(!stdout.contains('\u{1b}'), "{stdout:?}");
    }
}

#[cfg(feature = "provider-openai")]
mod run {
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        thread::{self, JoinHandle},
    };

    use serde_json::json;

    use super::*;

    /// Serve one Chat Completions stream with these text deltas, and return the endpoint URL.
    fn serve_one_completion(deltas: &[&str]) -> (String, JoinHandle<()>) {
        let mut body = String::new();
        for delta in deltas {
            let chunk = json!({
                "id": "chatcmpl_1",
                "object": "chat.completion.chunk",
                "choices": [{ "index": 0, "delta": { "content": delta }, "finish_reason": null }]
            });
            body.push_str("data: ");
            body.push_str(&chunk.to_string());
            body.push_str("\n\n");
        }
        body.push_str(concat!(
            "data: {\"id\":\"chatcmpl_1\",\"object\":\"chat.completion.chunk\",",
            "\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],",
            "\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":4,\"total_tokens\":8}}\n\n",
            "data: [DONE]\n\n"
        ));

        serve_one_response(body)
    }

    /// Answer one request with this event stream, and return the endpoint URL.
    fn serve_one_response(body: String) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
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
            let mut request = vec![0u8; content_length];
            reader.read_exact(&mut request).unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        (endpoint, server)
    }

    /// Run one turn in which the model sends `deltas`.
    fn run_turn(deltas: &[&str], json_output: bool) -> Output {
        run_turn_with_tools(deltas, json_output, "none")
    }

    fn run_turn_with_tools(deltas: &[&str], json_output: bool, tools: &str) -> Output {
        let dir = TempDir::new();
        let workspace = dir.path("workspace");
        let data_dir = dir.path("data");
        let home = dir.path("home");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&home).unwrap();
        let (endpoint, server) = serve_one_completion(deltas);
        let mut args = vec![
            OsStr::new("run"),
            OsStr::new("hello"),
            OsStr::new("--workspace"),
            workspace.as_os_str(),
            OsStr::new("--data-dir"),
            data_dir.as_os_str(),
            OsStr::new("--provider"),
            OsStr::new("openai"),
            OsStr::new("--model"),
            OsStr::new("mock-model"),
            OsStr::new("--endpoint"),
            OsStr::new(&endpoint),
            OsStr::new("--tools"),
            OsStr::new(tools),
            OsStr::new("--memory"),
            OsStr::new("off"),
            OsStr::new("--observer"),
            OsStr::new("off"),
        ];
        if json_output {
            args.push(OsStr::new("--json"));
        }
        let output = oms_next(&home, args);
        assert_success(&output);
        server.join().unwrap();
        output
    }

    #[test]
    fn the_text_of_a_control_sequence_that_never_ends_is_printed() {
        let output = run_turn(&["a\x1b]rest of ", "the answer"], false);
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "arest of the answer\n"
        );
    }

    /// `head` does this once it has enough.
    #[test]
    fn a_reader_that_closes_the_pipe_does_not_crash_the_run() {
        let dir = TempDir::new();
        let workspace = dir.path("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let (endpoint, server) = serve_one_completion(&["first\n", "second\n"]);
        let mut child = set_home(
            &mut Command::new(env!("CARGO_BIN_EXE_oms-next")),
            &dir.path("home"),
        )
        .env("OPENAI_API_KEY", "sk-test-ops-cli-0123456789")
        .args(["run", "hello", "--workspace"])
        .arg(&workspace)
        .arg("--data-dir")
        .arg(dir.path("data"))
        .args(["--provider", "openai", "--model", "mock-model"])
        .args(["--endpoint", &endpoint, "--tools", "none"])
        .args(["--memory", "off", "--observer", "off"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
        drop(child.stdout.take());
        let output = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains("failed to write the answer"), "{stderr}");
        assert!(!stderr.contains("panicked"), "{stderr}");
        // Only now: a program that ended early never connects, and the server would wait forever.
        server.join().unwrap();
    }

    #[test]
    fn skipped_notices_are_printed_to_stderr_without_control_sequences() {
        for json_output in [false, true] {
            let output = run_turn_with_tools(&["done"], json_output, "bogus\x1b[2J");
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(
                stderr.contains("note: Ignored unknown tool pack `bogus`"),
                "{stderr:?}"
            );
            assert!(!stderr.contains('\x1b'), "{stderr:?}");
            if json_output {
                let summary: Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(summary["final_text"], "done");
            }
        }
    }

    /// Windows has no signals, and ends a console program in other ways.
    #[cfg(all(unix, feature = "tool-shell"))]
    mod signals {
        use std::{
            process::{Child, Stdio},
            time::{Duration, Instant},
        };

        use oms_confinement::process_is_running;
        use rustix::process::{Pid, Signal, kill_process};

        use super::*;
        use crate::user_dirs::config_path;

        /// Starts a process in the background, so that killing only the shell is not enough.
        const SHELL_COMMAND: &str = "sleep 60 & echo $! > sleep.tmp; mv sleep.tmp sleep.pid; wait";

        /// Serve one response in which the model calls the shell.
        fn serve_shell_call() -> (String, JoinHandle<()>) {
            let arguments = json!({ "command": SHELL_COMMAND }).to_string();
            let call = json!({
                "id": "chatcmpl_1",
                "object": "chat.completion.chunk",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_1",
                            "type": "function",
                            "function": { "name": "shell", "arguments": arguments }
                        }]
                    },
                    "finish_reason": null
                }]
            });
            let finish = json!({
                "id": "chatcmpl_1",
                "object": "chat.completion.chunk",
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
                "usage": { "prompt_tokens": 4, "completion_tokens": 4, "total_tokens": 8 }
            });
            serve_one_response(format!(
                "data: {call}\n\ndata: {finish}\n\ndata: [DONE]\n\n"
            ))
        }

        /// A command that runs `oms-next` with SIGHUP ignored, as `nohup` does.
        fn oms_next_ignoring_hangup(dir: &TempDir, subcommand: &[&str]) -> Command {
            let home = dir.path("home");
            let workspace = dir.path("workspace");
            let config = config_path(&home);
            fs::create_dir_all(config.parent().unwrap()).unwrap();
            fs::create_dir_all(&workspace).unwrap();
            // These tests must not depend on what the kernel can confine.
            fs::write(config, "shell_sandbox = \"off\"\n").unwrap();
            let mut command = Command::new("sh");
            set_home(&mut command, &home)
                .args(["-c", "trap '' HUP; exec \"$0\" \"$@\""])
                .arg(env!("CARGO_BIN_EXE_oms-next"))
                .args(subcommand)
                .arg("--workspace")
                .arg(workspace)
                .arg("--data-dir")
                .arg(dir.path("data"))
                .args(["--provider", "openai", "--model", "mock-model"])
                .args(["--tools", "shell", "--memory", "off", "--auto-approve"])
                .env("OPENAI_API_KEY", "sk-test-ops-cli-0123456789")
                .stderr(Stdio::piped());
            command
        }

        fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !done() {
                assert!(Instant::now() < deadline, "timed out waiting until {what}");
                thread::sleep(Duration::from_millis(20));
            }
        }

        /// Wait for the shell command, send SIGHUP, which must stay ignored, and SIGTERM to
        /// `oms-next`, and check that both end.
        /// Returns what `oms-next` wrote to stderr.
        fn terminate_during_shell_command(dir: &TempDir, mut child: Child) -> String {
            let pid_file = dir.path("workspace/sleep.pid");
            wait_until("the shell command runs", || pid_file.exists());
            let sleep_pid = fs::read_to_string(&pid_file).unwrap();
            let sleep_pid: u32 = sleep_pid.trim().parse().unwrap();
            assert!(process_is_running(sleep_pid));
            assert_hangup_is_ignored(&child);

            kill_process(Pid::from_child(&child), Signal::TERM).unwrap();

            wait_until("oms-next exits", || child.try_wait().unwrap().is_some());
            let output = child.wait_with_output().unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            assert_eq!(output.status.code(), Some(1), "{stderr}");
            assert!(stderr.contains("error: interrupted"), "{stderr}");
            wait_until("the shell command is killed", || {
                !process_is_running(sleep_pid)
            });
            stderr
        }

        /// SIGHUP was ignored at the start of `oms-next`, and must not have a handler now.
        fn assert_hangup_is_ignored(child: &Child) {
            #[cfg(target_os = "linux")]
            {
                let status = fs::read_to_string(format!("/proc/{}/status", child.id())).unwrap();
                let ignored = status
                    .lines()
                    .find_map(|line| line.strip_prefix("SigIgn:"))
                    .unwrap();
                let ignored = u64::from_str_radix(ignored.trim(), 16).unwrap();
                assert_eq!(ignored & 1, 1, "SIGHUP must stay ignored");
            }
            // Other systems do not show the mask, but a handler would end the program with the same
            // text as SIGTERM does. So this only checks that the signal does not kill it.
            kill_process(Pid::from_child(child), Signal::HUP).unwrap();
        }

        #[test]
        fn sigterm_ends_run_and_kills_its_shell_command() {
            let dir = TempDir::new();
            let (endpoint, server) = serve_shell_call();
            let child = oms_next_ignoring_hangup(&dir, &["run", "hello"])
                .args(["--observer", "off", "--endpoint", &endpoint])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            let stderr = terminate_during_shell_command(&dir, child);
            // Only a turn that ran to its end reports this. Its outcome is in the session.
            assert!(stderr.contains("[turn_failed:CANCELLED]"), "{stderr}");
            server.join().unwrap();
        }

        #[cfg(feature = "frontend-acp")]
        #[test]
        fn sigterm_ends_acp_and_kills_its_shell_command() {
            let dir = TempDir::new();
            let (endpoint, server) = serve_shell_call();
            let mut child = oms_next_ignoring_hangup(&dir, &["acp"])
                .env("OPENAI_BASE_URL", &endpoint)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut responses = BufReader::new(child.stdout.take().unwrap());
            // `stdin` stays open, so only the signal can end the server.
            let mut stdin = child.stdin.take().unwrap();
            let initialize = json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": { "protocolVersion": 1, "clientCapabilities": {} }
            });
            let new_session = json!({
                "jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {}
            });
            writeln!(stdin, "{initialize}\n{new_session}").unwrap();
            let session_id = loop {
                let mut line = String::new();
                assert_ne!(responses.read_line(&mut line).unwrap(), 0, "acp ended");
                let response: Value = serde_json::from_str(&line).unwrap();
                if response["id"] == 2 {
                    break response["result"]["sessionId"].as_str().unwrap().to_owned();
                }
            };
            let prompt = json!({
                "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
                "params": { "sessionId": session_id, "text": "hello" }
            });
            writeln!(stdin, "{prompt}").unwrap();
            terminate_during_shell_command(&dir, child);
            server.join().unwrap();
        }
    }

    #[test]
    fn model_text_is_printed_without_terminal_control_sequences() {
        let text = "a\x1b]52;c;eA==\x07b\u{009B}2Jc";
        let whole = [text];
        let split = ["a\x1b]52;c;e", "A==\x07b\u{009B}", "2Jc"];

        for deltas in [&whole[..], &split[..]] {
            let output = run_turn(deltas, false);
            assert_eq!(String::from_utf8(output.stdout).unwrap(), "ab2Jc\n");
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(
                !stderr.contains(['\x1b', '\x07', '\u{009B}']),
                "control character on stderr: {stderr:?}"
            );

            let output = run_turn(deltas, true);
            let summary: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(summary["final_text"], text, "JSON keeps the original text");
        }
    }
}
