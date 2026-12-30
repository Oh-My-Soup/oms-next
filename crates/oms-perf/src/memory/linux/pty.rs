//! Bounded real-PTY session used by all memory cases.

use std::{
    collections::VecDeque,
    ffi::OsStr,
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::{ffi::OsStrExt as _, fs::OpenOptionsExt as _, process::CommandExt as _},
    process::Command,
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use rustix::{
    io::{FdFlags, fcntl_setfd},
    pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
    termios::{Winsize, tcsetwinsize},
};

use crate::{
    PerfError,
    startup::{fixture::StartupFixture, process::ProcessTree},
};

pub(super) const CAPTURE_LIMIT: usize = 64 * 1024;
pub(super) const PTY_COLUMNS: u16 = 120;
pub(super) const PTY_ROWS: u16 = 36;
const COMPOSER_BORDER: &[u8] = "╰─".as_bytes();

#[derive(Debug, Clone, Copy)]
enum AnsiState {
    Ground,
    Escape,
    Csi,
    Osc,
    OscEscape,
}

struct TerminalCapture {
    ansi: AnsiState,
    visible: VecDeque<u8>,
    first_offset: u64,
    next_offset: u64,
    ended: bool,
}

impl TerminalCapture {
    fn new() -> Self {
        Self {
            ansi: AnsiState::Ground,
            visible: VecDeque::with_capacity(CAPTURE_LIMIT),
            first_offset: 0,
            next_offset: 0,
            ended: false,
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            match self.ansi {
                AnsiState::Ground if byte == 0x1b => self.ansi = AnsiState::Escape,
                AnsiState::Ground => self.push(byte),
                AnsiState::Escape if byte == b'[' => self.ansi = AnsiState::Csi,
                AnsiState::Escape if matches!(byte, b']' | b'_') => self.ansi = AnsiState::Osc,
                AnsiState::Escape => self.ansi = AnsiState::Ground,
                AnsiState::Csi if (b'@'..=b'~').contains(&byte) => self.ansi = AnsiState::Ground,
                AnsiState::Osc if byte == 0x07 => self.ansi = AnsiState::Ground,
                AnsiState::Osc if byte == 0x1b => self.ansi = AnsiState::OscEscape,
                AnsiState::Csi | AnsiState::Osc => {}
                AnsiState::OscEscape if byte == b'\\' => self.ansi = AnsiState::Ground,
                AnsiState::OscEscape if byte == 0x1b => {}
                AnsiState::OscEscape => self.ansi = AnsiState::Osc,
            }
        }
    }

    fn push(&mut self, byte: u8) {
        if self.visible.len() == CAPTURE_LIMIT {
            let _oldest = self.visible.pop_front();
            self.first_offset = self.first_offset.saturating_add(1);
        }
        self.visible.push_back(byte);
        self.next_offset = self.next_offset.saturating_add(1);
    }

    fn mark(&self) -> u64 {
        self.next_offset
    }

    #[cfg(test)]
    fn has_marker_then_redraw(&self, after: u64, marker: &[u8]) -> bool {
        self.has_markers_then_redraw(after, &[marker])
    }

    fn has_markers_then_redraw(&self, after: u64, markers: &[&[u8]]) -> bool {
        let mut cursor = self.relative_start(after);
        for marker in markers {
            let Some(marker_at) = self.find_visible(marker, cursor) else {
                return false;
            };
            cursor = marker_at.saturating_add(marker.len());
        }
        self.find_visible(COMPOSER_BORDER, cursor).is_some()
    }

    fn has_marker_and_border(&self, after: u64, marker: &[u8]) -> bool {
        self.has_markers_then_redraw(after, &[marker])
    }

    fn has_markers(&self, after: u64, markers: &[&[u8]]) -> bool {
        let mut cursor = self.relative_start(after);
        for marker in markers {
            let Some(marker_at) = self.find_visible(marker, cursor) else {
                return false;
            };
            cursor = marker_at.saturating_add(marker.len());
        }
        true
    }

    fn relative_start(&self, offset: u64) -> usize {
        usize::try_from(offset.saturating_sub(self.first_offset))
            .unwrap_or(usize::MAX)
            .min(self.visible.len())
    }

    fn find_visible(&self, needle: &[u8], start: usize) -> Option<usize> {
        if needle.is_empty() {
            return Some(start.min(self.visible.len()));
        }
        let end = self.visible.len().checked_sub(needle.len())?;
        (start..=end).find(|candidate| {
            self.visible
                .iter()
                .skip(*candidate)
                .zip(needle)
                .all(|(actual, expected)| actual == expected)
        })
    }

    fn diagnostic(&self) -> String {
        String::from_utf8_lossy(&self.visible.iter().copied().collect::<Vec<_>>()).into_owned()
    }
}

struct Shared {
    capture: Mutex<TerminalCapture>,
    changed: Condvar,
}

pub(super) struct TuiSession {
    terminal: Option<File>,
    process: ProcessTree,
    shared: Arc<Shared>,
    reader: Option<JoinHandle<()>>,
}

impl TuiSession {
    pub(super) fn spawn(
        binary: &std::path::Path,
        fixture: &StartupFixture,
        provider_endpoint: Option<&str>,
        tools: &str,
    ) -> Result<Self, PerfError> {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)
            .map_err(|source| PerfError::operation("open memory PTY", source))?;
        fcntl_setfd(&master, FdFlags::CLOEXEC)
            .map_err(|source| PerfError::operation("set memory PTY close-on-exec", source))?;
        grantpt(&master).map_err(|source| PerfError::operation("grant memory PTY", source))?;
        unlockpt(&master).map_err(|source| PerfError::operation("unlock memory PTY", source))?;
        let name = ptsname(&master, Vec::new())
            .map_err(|source| PerfError::operation("resolve memory PTY", source))?;
        let program_side = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(OpenptFlags::NOCTTY.bits().cast_signed())
            .open(OsStr::from_bytes(name.to_bytes()))
            .map_err(|source| PerfError::operation("open memory PTY slave", source))?;
        tcsetwinsize(
            &program_side,
            Winsize {
                ws_row: PTY_ROWS,
                ws_col: PTY_COLUMNS,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        )
        .map_err(|source| PerfError::operation("size memory PTY", source))?;

        let mut command = Command::new(binary);
        command.arg("tui");
        if let Some(endpoint) = provider_endpoint {
            command
                .args([
                    "--provider",
                    "openai",
                    "--model",
                    "gpt-4o-mini",
                    "--endpoint",
                ])
                .arg(endpoint)
                .args(["--effort", "off", "--auto-approve"]);
        } else {
            command.arg("--offline");
        }
        command
            .args(["--tools", tools, "--memory", "off"])
            .arg("--workspace")
            .arg(&fixture.workspace)
            .arg("--data-dir")
            .arg(&fixture.data_dir)
            .stdin(
                program_side
                    .try_clone()
                    .map_err(|source| PerfError::operation("clone memory PTY stdin", source))?,
            )
            .stdout(
                program_side
                    .try_clone()
                    .map_err(|source| PerfError::operation("clone memory PTY stdout", source))?,
            )
            .stderr(program_side)
            .process_group(0);
        fixture.isolate(&mut command);
        if provider_endpoint.is_some() {
            command.env("OPENAI_API_KEY", super::provider::LOCAL_API_KEY);
        }
        let child = command
            .spawn()
            .map_err(|source| PerfError::operation("spawn oms-next memory TUI", source))?;
        let process = ProcessTree::new(child);
        let terminal = File::from(master);
        let mut read_end = terminal
            .try_clone()
            .map_err(|source| PerfError::operation("clone memory PTY reader", source))?;
        let shared = Arc::new(Shared {
            capture: Mutex::new(TerminalCapture::new()),
            changed: Condvar::new(),
        });
        let reader_shared = Arc::clone(&shared);
        let reader = thread::spawn(move || {
            let mut chunk = [0_u8; 4096];
            loop {
                let count = loop {
                    match read_end.read(&mut chunk) {
                        Ok(count) => break count,
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => break 0,
                    }
                };
                let mut capture = reader_shared
                    .capture
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if count == 0 {
                    capture.ended = true;
                } else if let Some(read) = chunk.get(..count) {
                    capture.feed(read);
                }
                reader_shared.changed.notify_all();
                if count == 0 {
                    break;
                }
            }
        });
        Ok(Self {
            terminal: Some(terminal),
            process,
            shared,
            reader: Some(reader),
        })
    }

    pub(super) fn pid(&self) -> Result<u32, PerfError> {
        self.process.pid()
    }

    pub(super) fn mark(&self) -> u64 {
        self.shared
            .capture
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mark()
    }

    pub(super) fn send_line(&mut self, line: &str) -> Result<u64, PerfError> {
        let mark = self.mark();
        let terminal = self.terminal.as_mut().ok_or_else(|| PerfError::Workload {
            context: "write memory TUI input",
            detail: "PTY was already closed".to_owned(),
        })?;
        terminal
            .write_all(line.as_bytes())
            .and_then(|()| terminal.write_all(b"\r"))
            .and_then(|()| terminal.flush())
            .map_err(|source| PerfError::operation("write memory TUI input", source))?;
        Ok(mark)
    }

    pub(super) fn wait_for_frame(
        &mut self,
        after: u64,
        marker: &str,
        deadline: Instant,
        context: &'static str,
    ) -> Result<(), PerfError> {
        let mut capture = self
            .shared
            .capture
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if capture.has_marker_and_border(after, marker.as_bytes()) {
                return Ok(());
            }
            if capture.ended {
                let diagnostic = capture.diagnostic();
                drop(capture);
                let status = self
                    .process
                    .try_wait()?
                    .map_or_else(|| "unknown".to_owned(), |status| status.to_string());
                return Err(PerfError::Workload {
                    context,
                    detail: format!(
                        "oms-next ended before frame milestone; status={status}; bounded terminal output={diagnostic:?}"
                    ),
                });
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let diagnostic = capture.diagnostic();
                return Err(PerfError::Workload {
                    context,
                    detail: format!(
                        "deadline expired before marker {marker:?} and composer border; bounded terminal output={diagnostic:?}"
                    ),
                });
            }
            capture = self
                .shared
                .changed
                .wait_timeout(capture, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }

    pub(super) fn wait_for_markers(
        &mut self,
        after: u64,
        markers: &[&[u8]],
        deadline: Instant,
        context: &'static str,
    ) -> Result<(), PerfError> {
        let mut capture = self
            .shared
            .capture
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if capture.has_markers(after, markers) {
                return Ok(());
            }
            if capture.ended {
                let diagnostic = capture.diagnostic();
                drop(capture);
                let status = self
                    .process
                    .try_wait()?
                    .map_or_else(|| "unknown".to_owned(), |status| status.to_string());
                return Err(PerfError::Workload {
                    context,
                    detail: format!(
                        "oms-next ended before milestone; status={status}; bounded terminal output={diagnostic:?}"
                    ),
                });
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let diagnostic = capture.diagnostic();
                return Err(PerfError::Workload {
                    context,
                    detail: format!(
                        "deadline expired before ordered markers {markers:?}; bounded terminal output={diagnostic:?}"
                    ),
                });
            }
            capture = self
                .shared
                .changed
                .wait_timeout(capture, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }

    pub(super) fn shutdown(mut self, deadline: Instant) -> Result<(), PerfError> {
        if let Some(terminal) = self.terminal.as_mut() {
            terminal
                .write_all(b"\x11")
                .map_err(|source| PerfError::operation("send Ctrl+Q to memory TUI", source))?;
        }
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(2));
        let status = self.process.wait_or_kill(remaining)?;
        drop(self.terminal.take());
        if let Some(reader) = self.reader.take() {
            let _joined = reader.join();
        }
        if !status.success() {
            return Err(PerfError::Workload {
                context: "stop oms-next memory TUI",
                detail: format!("process exited with {status}"),
            });
        }
        Ok(())
    }
}

impl Drop for TuiSession {
    fn drop(&mut self) {
        drop(self.terminal.take());
        if let Some(reader) = self.reader.take() {
            let _cleanup = self.process.wait_or_kill(Duration::ZERO);
            let _joined = reader.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_ansi_utf8_marker_requires_later_composer_redraw() {
        let mut capture = TerminalCapture::new();
        capture.feed(b"\x1b[31mReady (nor");
        capture.feed(b"mal)\x1b[0m\xe2\x95\xb0");
        assert!(!capture.has_marker_then_redraw(0, b"Ready (normal)"));
        capture.feed(b"\xe2\x94\x80");
        assert!(capture.has_marker_then_redraw(0, b"Ready (normal)"));
    }

    #[test]
    fn initial_frame_requires_marker_before_composer_border() {
        let mut capture = TerminalCapture::new();
        capture.feed("╰─ Ready (normal)".as_bytes());
        assert!(!capture.has_marker_and_border(0, b"Ready (normal)"));
        capture.feed(" ╰─".as_bytes());
        assert!(capture.has_marker_and_border(0, b"Ready (normal)"));
    }

    #[test]
    fn old_marker_does_not_satisfy_a_new_gate() {
        let mut capture = TerminalCapture::new();
        capture.feed("DONE╰─".as_bytes());
        let mark = capture.mark();
        capture.feed("other╰─".as_bytes());
        assert!(!capture.has_marker_then_redraw(mark, b"DONE"));
        capture.feed("DONE".as_bytes());
        assert!(!capture.has_marker_then_redraw(mark, b"DONE"));
        capture.feed("╰─".as_bytes());
        assert!(capture.has_marker_then_redraw(mark, b"DONE"));
    }

    #[test]
    fn ordered_markers_require_the_rendered_footer_after_the_response() {
        let mut capture = TerminalCapture::new();
        capture.feed(b"DONE");
        assert!(!capture.has_markers(0, &[b"DONE", b"openai/gpt-4o-mini"]));
        capture.feed(b" openai/gpt-4o-mini");
        assert!(capture.has_markers(0, &[b"DONE", b"openai/gpt-4o-mini"]));
    }

    #[test]
    fn capture_is_bounded() {
        let mut capture = TerminalCapture::new();
        capture.feed(&vec![b'x'; CAPTURE_LIMIT + 10]);
        assert_eq!(capture.visible.len(), CAPTURE_LIMIT);
        assert_eq!(capture.first_offset, 10);
    }
}
