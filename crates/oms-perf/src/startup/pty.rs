//! Real-PTY first-frame measurement and bounded terminal parsing.

use std::{
    ffi::OsStr,
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::{ffi::OsStrExt as _, fs::OpenOptionsExt as _, process::CommandExt as _},
    process::Command,
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

use rustix::{
    io::{FdFlags, fcntl_setfd},
    pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
    termios::{Winsize, tcsetwinsize},
};

use super::{
    fixture::StartupFixture,
    process::{BoundedBuffer, ProcessTree},
    unix::BinaryIdentity,
};
use crate::PerfError;

const CAPTURE_LIMIT: usize = 64 * 1024;
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy)]
enum AnsiState {
    Ground,
    Escape,
    Csi,
    Osc,
    OscEscape,
}

struct ByteMatcher {
    needle: &'static [u8],
    matched: usize,
    found: bool,
}

impl ByteMatcher {
    const fn new(needle: &'static [u8]) -> Self {
        Self {
            needle,
            matched: 0,
            found: needle.is_empty(),
        }
    }

    fn feed(&mut self, byte: u8) {
        if self.found {
            return;
        }
        while self.matched > 0 && self.needle.get(self.matched).copied() != Some(byte) {
            self.matched = prefix_fallback(self.needle, self.matched);
        }
        if self.needle.get(self.matched).copied() == Some(byte) {
            self.matched += 1;
            self.found = self.matched == self.needle.len();
        }
    }
}

fn prefix_fallback(needle: &[u8], matched: usize) -> usize {
    let mut candidate = matched.saturating_sub(1);
    while candidate > 0 {
        let prefix = needle.get(..candidate);
        let suffix = needle.get(matched - candidate..matched);
        if prefix == suffix {
            return candidate;
        }
        candidate -= 1;
    }
    0
}

struct FirstFrameParser {
    state: AnsiState,
    visible: BoundedBuffer,
    offline: ByteMatcher,
    composer_border: ByteMatcher,
}

impl FirstFrameParser {
    fn new(limit: usize) -> Self {
        Self {
            state: AnsiState::Ground,
            visible: BoundedBuffer::new(limit),
            offline: ByteMatcher::new(b"offline"),
            composer_border: ByteMatcher::new("╰─".as_bytes()),
        }
    }

    fn feed(&mut self, chunk: &[u8]) {
        for &byte in chunk {
            match self.state {
                AnsiState::Ground if byte == 0x1b => self.state = AnsiState::Escape,
                AnsiState::Ground => self.push_visible(byte),
                AnsiState::Escape if byte == b'[' => self.state = AnsiState::Csi,
                AnsiState::Escape if byte == b']' || byte == b'_' => {
                    self.state = AnsiState::Osc;
                }
                AnsiState::Escape => self.state = AnsiState::Ground,
                AnsiState::Csi if (b'@'..=b'~').contains(&byte) => {
                    self.state = AnsiState::Ground;
                }
                AnsiState::Osc if byte == 0x07 => self.state = AnsiState::Ground,
                AnsiState::Osc if byte == 0x1b => self.state = AnsiState::OscEscape,
                AnsiState::Csi | AnsiState::Osc => {}
                AnsiState::OscEscape if byte == b'\\' => self.state = AnsiState::Ground,
                AnsiState::OscEscape if byte == 0x1b => {}
                AnsiState::OscEscape => self.state = AnsiState::Osc,
            }
        }
    }

    fn push_visible(&mut self, byte: u8) {
        self.visible.push(byte);
        self.offline.feed(byte.to_ascii_lowercase());
        self.composer_border.feed(byte);
    }

    const fn ready(&self) -> bool {
        self.offline.found && self.composer_border.found
    }

    fn diagnostic(&self) -> String {
        String::from_utf8_lossy(&self.visible.to_vec()).into_owned()
    }
}

struct PtyShared {
    state: Mutex<PtyState>,
    changed: Condvar,
}

struct PtyState {
    parser: FirstFrameParser,
    ended: bool,
}

pub(super) fn measure_tui_first_frame(
    binary: &BinaryIdentity,
    fixture: &StartupFixture,
    timeout: Duration,
) -> Result<Duration, PerfError> {
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)
        .map_err(|source| PerfError::operation("open startup PTY", source))?;
    fcntl_setfd(&master, FdFlags::CLOEXEC)
        .map_err(|source| PerfError::operation("set startup PTY close-on-exec", source))?;
    grantpt(&master).map_err(|source| PerfError::operation("grant startup PTY", source))?;
    unlockpt(&master).map_err(|source| PerfError::operation("unlock startup PTY", source))?;
    let name = ptsname(&master, Vec::new())
        .map_err(|source| PerfError::operation("resolve startup PTY", source))?;
    let program_side = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(OpenptFlags::NOCTTY.bits().cast_signed())
        .open(OsStr::from_bytes(name.to_bytes()))
        .map_err(|source| PerfError::operation("open startup PTY slave", source))?;
    tcsetwinsize(
        &program_side,
        Winsize {
            ws_row: 36,
            ws_col: 120,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )
    .map_err(|source| PerfError::operation("size startup PTY", source))?;

    let mut command = Command::new(&binary.path);
    command
        .args(["tui", "--offline", "--tools", "none", "--memory", "off"])
        .arg("--workspace")
        .arg(&fixture.workspace)
        .arg("--data-dir")
        .arg(&fixture.data_dir)
        .stdin(
            program_side
                .try_clone()
                .map_err(|source| PerfError::operation("clone startup PTY stdin", source))?,
        )
        .stdout(
            program_side
                .try_clone()
                .map_err(|source| PerfError::operation("clone startup PTY stdout", source))?,
        )
        .stderr(program_side)
        .process_group(0);
    fixture.isolate(&mut command);

    let started = Instant::now();
    let child = command
        .spawn()
        .map_err(|source| PerfError::operation("spawn oms-next TUI", source))?;
    drop(command);
    let mut process = ProcessTree::new(child);
    let mut terminal = File::from(master);
    let mut reader = terminal
        .try_clone()
        .map_err(|source| PerfError::operation("clone startup PTY reader", source))?;
    let shared = Arc::new(PtyShared {
        state: Mutex::new(PtyState {
            parser: FirstFrameParser::new(CAPTURE_LIMIT),
            ended: false,
        }),
        changed: Condvar::new(),
    });
    let reader_shared = Arc::clone(&shared);
    let reader_thread = thread::spawn(move || {
        let mut chunk = [0_u8; 4096];
        loop {
            let count = loop {
                match reader.read(&mut chunk) {
                    Ok(count) => break count,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break 0,
                }
            };
            let mut state = reader_shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if count == 0 {
                state.ended = true;
            } else if let Some(read) = chunk.get(..count) {
                state.parser.feed(read);
            } else {
                state.ended = true;
            }
            reader_shared.changed.notify_all();
            if count == 0 {
                break;
            }
        }
    });

    let deadline = started + timeout;
    let mut state = shared
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while !state.parser.ready() && !state.ended {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        state = shared
            .changed
            .wait_timeout(state, remaining)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0;
    }
    let ready = state.parser.ready();
    let diagnostic = (!ready).then(|| state.parser.diagnostic());
    drop(state);
    let elapsed = started.elapsed();

    if ready {
        terminal
            .write_all(b"\x11")
            .map_err(|source| PerfError::operation("send Ctrl+Q to oms-next TUI", source))?;
    }
    let status = process.wait_or_kill(SHUTDOWN_GRACE)?;
    drop(terminal);
    let _reader_done = reader_thread.join();

    if !ready {
        return Err(PerfError::Workload {
            context: "wait for oms-next first rendered frame",
            detail: format!(
                "timed out or process ended after {} ms; bounded terminal output: {}",
                timeout.as_millis(),
                diagnostic.unwrap_or_default()
            ),
        });
    }
    if !status.success() {
        return Err(PerfError::Workload {
            context: "stop oms-next TUI after first frame",
            detail: format!("process exited with {status}"),
        });
    }
    Ok(elapsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_frame_parser_handles_split_ansi_and_utf8_chunks() {
        let mut parser = FirstFrameParser::new(128);
        for chunk in [
            &b"\x1b[3"[..],
            &b"1mOFF"[..],
            &b"LINE\x1b]0;title\x1b"[..],
            &b"\\\xe2"[..],
            &b"\x95\xb0\xe2\x94"[..],
            &b"\x80 ready"[..],
        ] {
            parser.feed(chunk);
        }
        assert!(parser.ready());
        let visible = parser.diagnostic();
        assert!(visible.contains("OFFLINE"));
        assert!(visible.contains("╰─"));
        assert!(!visible.contains("31m"));
    }

    #[test]
    fn byte_matcher_handles_overlapping_utf8_prefix() {
        let mut matcher = ByteMatcher::new("╰─".as_bytes());
        for &byte in "╰╰─".as_bytes() {
            matcher.feed(byte);
        }
        assert!(matcher.found);
    }

    #[test]
    fn byte_matcher_handles_ascii_self_overlap_and_split_feeds() {
        let mut matcher = ByteMatcher::new(b"abab");
        for chunk in [&b"xxaba"[..], &b"bab"[..]] {
            for &byte in chunk {
                matcher.feed(byte);
            }
        }
        assert!(matcher.found);
    }
}
