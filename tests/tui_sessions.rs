//! Sessions and settings in the terminal UI, from the command line to the files that are saved.
//! Windows has another kind of pseudoterminal, which the test code does not support.

#![forbid(unsafe_code)]
#![cfg(all(unix, feature = "frontend-tui", feature = "provider-ollama"))]
#![allow(clippy::unwrap_used, reason = "test code")]

#[path = "support/ollama.rs"]
mod ollama;
#[path = "support/ollama_server.rs"]
mod ollama_server;
#[path = "support/terminal.rs"]
mod terminal;
#[path = "support/user_dirs.rs"]
mod user_dirs;

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    thread,
    time::{Duration, Instant},
};

use oms_next::config::{ApprovalModeChoice, OmsNextConfig};
use serde_json::Value;

use self::terminal::{TerminalProgram, contains};

/// Enters the alternate screen, which hides everything that was printed before.
const FULL_SCREEN: &str = "\x1b[?1049h";

/// A user with a workspace and a model.
struct User {
    dir: PathBuf,
    model: String,
}

impl User {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("oms-next-tui-{label}-{}", std::process::id()));
        fs::create_dir_all(dir.join("workspace")).unwrap();
        OmsNextConfig::default()
            .save_to_path(&dir.join("used.toml"))
            .unwrap();
        Self {
            dir,
            model: ollama::serve_answers(),
        }
    }

    /// The program with `options` in front of those that every run gets.
    fn command(&self, options: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_oms-next"));
        user_dirs::set_home(&mut command, &self.dir.join("home"))
            .env_remove("OLLAMA_API_KEY")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .args(options.split_whitespace())
            .arg("--config")
            .arg(self.dir.join("used.toml"))
            .arg("--workspace")
            .arg(self.dir.join("workspace"))
            .arg("--data-dir")
            .arg(self.dir.join("data"))
            .args(["--provider", "ollama", "--model", "first", "--endpoint"])
            .arg(&self.model)
            .args(["--tools", "none", "--memory", "off", "--observer", "off"]);
        command
    }

    fn run(&self, options: &str) -> Output {
        self.command(options).output().unwrap()
    }

    /// Run one prompt without the UI, and return the number of its session.
    fn prompt(&self, options: &str) -> u64 {
        let output = self.run(&format!("--json run {options}"));
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(answer["final_text"], ollama::ANSWER);
        answer["session_id"].as_u64().unwrap()
    }

    fn start(&self, options: &str) -> TerminalProgram {
        TerminalProgram::start(self.command(options))
    }

    fn config(&self) -> OmsNextConfig {
        OmsNextConfig::load_from_path(&self.dir.join("used.toml")).unwrap()
    }

    /// The number of messages of each saved session.
    fn message_counts(&self) -> Vec<(u64, u64)> {
        let output = Command::new(env!("CARGO_BIN_EXE_oms-next"))
            .args(["session", "list", "--json", "--data-dir"])
            .arg(self.dir.join("data"))
            .output()
            .unwrap();
        let sessions: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
        sessions
            .iter()
            .map(|session| {
                (
                    session["session_id"].as_u64().unwrap(),
                    session["message_count"].as_u64().unwrap(),
                )
            })
            .collect()
    }
}

impl Drop for User {
    fn drop(&mut self) {
        // A failed test has already reported its own problem.
        fs::remove_dir_all(&self.dir).ok();
    }
}

fn wait_for_text(ui: &TerminalProgram, text: &str) {
    ui.wait_for(text, |output| contains(output, text));
}

fn quit(mut ui: TerminalProgram) {
    // Ctrl+Q quits unconditionally even if the TUI has not yet drained TurnCompleted after SQLite
    // committed (whereas a single Ctrl+C cancels an active turn first).
    ui.send(b"\x11");
    let (status, output) = ui.finish();
    assert!(
        status.success(),
        "{status}: {}",
        String::from_utf8_lossy(&output)
    );
}

fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !condition() {
        assert!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn every_way_to_resume_shows_the_history_of_that_session() {
    for (index, (options, shown, hidden)) in [
        ("-c", "Giraffe0815", "Zebra4711"),
        ("tui --continue", "Giraffe0815", "Zebra4711"),
        ("-r 1", "Zebra4711", "Giraffe0815"),
        ("tui --resume=1", "Zebra4711", "Giraffe0815"),
        ("--session-id 1", "Zebra4711", "Giraffe0815"),
        ("--offline -r 1", "Zebra4711", "Giraffe0815"),
    ]
    .into_iter()
    .enumerate()
    {
        let user = User::new(&format!("resume-{index}"));
        assert_eq!(user.prompt("Zebra4711"), 1);
        assert_eq!(user.prompt("Giraffe0815"), 2);
        let ui = user.start(options);
        wait_for_text(&ui, shown);
        assert!(!contains(&ui.output(), hidden), "{options}");
        quit(ui);
    }
}

#[test]
fn a_session_is_chosen_from_the_list_and_goes_on() {
    let user = User::new("choose");
    assert_eq!(user.prompt("Zebra4711"), 1);
    assert_eq!(user.prompt("Giraffe0815"), 2);

    let mut ui = user.start("-r");
    wait_for_text(&ui, "Zebra4711");
    wait_for_text(&ui, "Giraffe0815");
    ui.send(b"\x1b[B\r");
    wait_for_text(&ui, "Resumed");
    ui.send(b"Lion1234\r");
    wait_until("the prompt is saved in session 1", || {
        user.message_counts() == [(1, 4), (2, 2)]
    });

    // The same list while a session is open. The filter finds the other one.
    ui.send(b"/resume\r");
    wait_for_text(&ui, "Filter:");
    ui.send(b"giraffe");
    wait_for_text(&ui, "1 of 2");
    ui.send(b"\x1b[B\r");
    // It waits until the session is open.
    ui.send(b"Tiger5678\r");
    wait_until("the prompt is saved in session 2", || {
        user.message_counts() == [(1, 4), (2, 4)]
    });
    quit(ui);
}

#[test]
fn closing_the_first_list_starts_a_new_session() {
    let user = User::new("esc");
    assert_eq!(user.prompt("Zebra4711"), 1);
    let mut ui = user.start("-r");
    wait_for_text(&ui, "Zebra4711");
    ui.send(b"\x1b");
    wait_for_text(&ui, "Started");
    ui.send(b"Lion1234\r");
    wait_until("the prompt is saved in a new session", || {
        user.message_counts() == [(1, 2), (2, 2)]
    });
    quit(ui);
}

#[test]
fn what_cannot_be_resumed_is_said_before_or_in_the_ui() {
    let user = User::new("missing");
    for options in ["-r 99", "tui -r 99"] {
        let (status, output) = user.start(options).finish();
        assert_eq!(status.code(), Some(1));
        let output = String::from_utf8_lossy(&output);
        assert!(output.contains("session 99 does not exist"), "{output}");
        assert!(!output.contains(FULL_SCREEN), "{output}");
    }
    // Options for the UI in front of another command would be lost.
    let output = user.run("--tools none run hello");
    assert_eq!(output.status.code(), Some(2));

    for options in ["-c", "-r"] {
        let ui = user.start(options);
        wait_for_text(&ui, "continue,");
        quit(ui);
    }
    let output = user.run("run -c hello");
    let notes = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{notes}");
    assert!(notes.contains("no saved session"), "{notes}");
    let last = user.prompt("-c again");
    assert_eq!(user.message_counts().last(), Some(&(last, 4)));
}

#[test]
fn settings_go_into_the_config_in_use_and_options_do_not() {
    let user = User::new("settings");
    let default_path = user_dirs::config_path(&user.dir.join("home"));
    let is_marked = |output: &[u8]| contains(output, "YOLO");

    // An option holds for one run.
    let ui = user.start("--yolo");
    ui.wait_for("the mode is shown", is_marked);
    quit(ui);
    assert_eq!(user.config(), OmsNextConfig::default());

    let mut ui = user.start("");
    wait_for_text(&ui, "v0.2.0");
    assert!(!is_marked(&ui.output()));
    ui.send(b"/settings approval yolo\r");
    ui.wait_for("the new mode is shown", is_marked);
    wait_until("the mode is saved", || {
        user.config().approval_mode == ApprovalModeChoice::Yolo
    });
    quit(ui);
    assert!(!default_path.exists());

    // The next run has it too, and says so where nobody would be asked.
    let ui = user.start("");
    ui.wait_for("the saved mode is shown", is_marked);
    quit(ui);
    let output = user.run("run hello");
    let notes = String::from_utf8_lossy(&output.stderr);
    assert!(notes.contains("approval_mode"), "{notes}");

    // `--auto-approve` is nothing that can be saved.
    let mut ui = user.start("--auto-approve");
    wait_for_text(&ui, "AUTO-APPROVE");
    ui.send(b"/settings approval default\r");
    wait_until("the mode is saved", || {
        user.config().approval_mode == ApprovalModeChoice::Default
    });
    quit(ui);
    assert_eq!(user.config(), OmsNextConfig::default());
}

#[test]
fn a_session_is_exported_into_the_workspace() {
    let user = User::new("export");
    assert_eq!(user.prompt("Zebra4711"), 1);
    let mut ui = user.start("-c");
    wait_for_text(&ui, "Zebra4711");
    ui.send(b"/export notes/talk.md\r");
    let path = user.dir.join("workspace/notes/talk.md");
    wait_until("the file is written", || path.exists());
    quit(ui);
    let document = fs::read_to_string(&path).unwrap();
    assert!(document.contains("## User\n\nZebra4711"), "{document}");
    assert!(document.contains(ollama::ANSWER), "{document}");
    assert_eq!(files_in(path.parent().unwrap()), ["talk.md"]);
}

fn files_in(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect()
}
