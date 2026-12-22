//! Runs a program in a pseudoterminal, as a terminal emulator does.

#![allow(
    dead_code,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::let_underscore_must_use,
    clippy::unwrap_used,
    reason = "test code; which functions a test program uses depends on the enabled features"
)]

use std::{
    ffi::OsStr,
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    process::{Child, Command, ExitStatus},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

use rustix::{
    io::{FdFlags, fcntl_setfd},
    process::{Pid, Signal, kill_process},
    pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
    termios::{Winsize, tcsetwinsize},
};

/// Longest wait for something that the program has to show or do.
const TIME_LIMIT: Duration = Duration::from_secs(20);

/// A running program and all that it has written to its terminal.
pub(crate) struct TerminalProgram {
    child: Child,
    terminal: File,
    output: Arc<Output>,
}

#[derive(Default)]
struct Output {
    state: Mutex<OutputState>,
    changed: Condvar,
}

#[derive(Default)]
struct OutputState {
    bytes: Vec<u8>,
    /// The program closed the terminal.
    ended: bool,
}

impl TerminalProgram {
    /// Start `command` in a terminal with 120 columns and 36 rows.
    pub(crate) fn start(mut command: Command) -> Self {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).expect("open a terminal");
        fcntl_setfd(&master, FdFlags::CLOEXEC).unwrap();
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let name = ptsname(&master, Vec::new()).unwrap();
        // The test must not get this terminal as its own.
        let program_side = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(OpenptFlags::NOCTTY.bits().cast_signed())
            .open(OsStr::from_bytes(name.to_bytes()))
            .unwrap();
        let size = Winsize {
            ws_row: 36,
            ws_col: 120,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        tcsetwinsize(&program_side, size).unwrap();

        let child = command
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .stdin(program_side.try_clone().unwrap())
            .stdout(program_side.try_clone().unwrap())
            .stderr(program_side)
            .spawn()
            .unwrap();
        // The command holds the side of the program open, which hides its end.
        drop(command);

        let terminal = File::from(master);
        let output = Arc::new(Output::default());
        let mut reader = terminal.try_clone().unwrap();
        let shared = Arc::clone(&output);
        thread::spawn(move || {
            let mut chunk = [0_u8; 8192];
            loop {
                // Linux reports an error once the program has closed the terminal.
                let count = reader.read(&mut chunk).unwrap_or(0);
                let mut state = shared.state.lock().unwrap();
                state.bytes.extend_from_slice(&chunk[..count]);
                state.ended = count == 0;
                shared.changed.notify_all();
                if count == 0 {
                    return;
                }
            }
        });
        Self {
            child,
            terminal,
            output,
        }
    }

    /// Wait until the output of the program satisfies `condition`.
    pub(crate) fn wait_for(&self, what: &str, condition: impl Fn(&[u8]) -> bool) {
        assert!(
            self.wait_for_up_to(TIME_LIMIT, &condition),
            "timed out or ended before {what}: {}",
            self.text()
        );
    }

    /// Like [`Self::wait_for`], but returns `false` if the time is over or the program ended.
    pub(crate) fn wait_for_up_to(
        &self,
        limit: Duration,
        condition: impl Fn(&[u8]) -> bool,
    ) -> bool {
        self.wait(limit, |state| condition(&state.bytes) || state.ended);
        condition(&self.output.state.lock().unwrap().bytes)
    }

    fn wait(&self, limit: Duration, done: impl Fn(&OutputState) -> bool) {
        let deadline = Instant::now() + limit;
        let mut state = self.output.state.lock().unwrap();
        while !done(&state) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            state = self.output.changed.wait_timeout(state, left).unwrap().0;
        }
    }

    /// Type `keys`.
    pub(crate) fn send(&mut self, keys: &[u8]) {
        self.terminal.write_all(keys).unwrap();
    }

    /// Ask the program to end, as `kill` does.
    pub(crate) fn terminate(&self) {
        kill_process(Pid::from_child(&self.child), Signal::TERM).unwrap();
    }

    /// Wait until the program ends. Returns its exit status and all that it wrote.
    pub(crate) fn finish(mut self) -> (ExitStatus, Vec<u8>) {
        self.wait(TIME_LIMIT, |state| state.ended);
        let mut state = self.output.state.lock().unwrap();
        if !state.ended {
            self.child.kill().unwrap();
        }
        assert!(
            state.ended,
            "the program did not end: {}",
            String::from_utf8_lossy(&state.bytes)
        );
        let bytes = std::mem::take(&mut state.bytes);
        drop(state);
        (self.child.wait().unwrap(), bytes)
    }

    /// All that the program has written so far.
    pub(crate) fn output(&self) -> Vec<u8> {
        self.output.state.lock().unwrap().bytes.clone()
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.output()).into_owned()
    }
}

impl Drop for TerminalProgram {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Whether `bytes` contains `part`.
pub(crate) fn contains(bytes: &[u8], part: &str) -> bool {
    bytes
        .windows(part.len())
        .any(|window| window == part.as_bytes())
}
