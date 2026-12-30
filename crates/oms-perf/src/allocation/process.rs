//! Timeout, cleanup, and bounded capture for allocation workers.

use std::{
    io::Read,
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[cfg(unix)]
use rustix::process::{Pid, Signal, kill_process_group};

use crate::{AllocationWorkerObservation, PerfError};

const POLL_INTERVAL: Duration = Duration::from_millis(10);
#[cfg(unix)]
const TERMINATE_GRACE: Duration = Duration::from_millis(250);

pub(super) fn run_worker(
    worker: &Path,
    case: &str,
    timeout: Duration,
    output_limit: usize,
) -> Result<AllocationWorkerObservation, PerfError> {
    let mut command = Command::new(worker);
    command
        .args(["--case", case, "--format", "json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_process_group(&mut command);
    let child = command
        .spawn()
        .map_err(|source| PerfError::AllocationWorkerSpawn {
            worker: worker.to_path_buf(),
            case: case.to_owned(),
            source,
        })?;
    let mut process = WorkerProcess::new(child);
    let child = process
        .child
        .as_mut()
        .ok_or_else(|| PerfError::AllocationWorkerProtocol {
            case: case.to_owned(),
            detail: "newly spawned worker was unavailable".to_owned(),
        })?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| PerfError::AllocationWorkerProtocol {
            case: case.to_owned(),
            detail: "worker stdout pipe was unavailable".to_owned(),
        })?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| PerfError::AllocationWorkerProtocol {
            case: case.to_owned(),
            detail: "worker stderr pipe was unavailable".to_owned(),
        })?;
    let (stdout_capture, stdout_thread) = capture_reader(stdout, output_limit);
    let (stderr_capture, stderr_thread) = capture_reader(stderr, output_limit);

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
        if let Some(status) = process.try_wait(case)? {
            break status;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            timed_out = true;
            break process.terminate_and_reap(case)?;
        }
        thread::sleep(remaining.min(POLL_INTERVAL));
    };

    join_capture(stdout_thread, case, "stdout")?;
    join_capture(stderr_thread, case, "stderr")?;
    let stdout = snapshot_capture(&stdout_capture);
    let stderr = snapshot_capture(&stderr_capture);

    if stdout.overflowed {
        return Err(PerfError::AllocationWorkerOutputTooLarge {
            case: case.to_owned(),
            stream: "stdout",
            max_bytes: output_limit,
        });
    }
    if stderr.overflowed {
        return Err(PerfError::AllocationWorkerOutputTooLarge {
            case: case.to_owned(),
            stream: "stderr",
            max_bytes: output_limit,
        });
    }
    if timed_out {
        return Err(PerfError::AllocationWorkerTimeout {
            case: case.to_owned(),
            timeout_seconds: timeout.as_secs(),
        });
    }
    if !status.success() {
        return Err(PerfError::AllocationWorkerExit {
            case: case.to_owned(),
            status: status.to_string(),
            stderr: String::from_utf8_lossy(&stderr.bytes).into_owned(),
        });
    }

    serde_json::from_slice(&stdout.bytes).map_err(|source| PerfError::AllocationWorkerJson {
        case: case.to_owned(),
        source,
    })
}

#[cfg(unix)]
fn configure_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(not(unix))]
fn configure_process_group(_command: &mut Command) {}

struct WorkerProcess {
    child: Option<Child>,
    #[cfg(unix)]
    process_group: Pid,
}

impl WorkerProcess {
    fn new(child: Child) -> Self {
        #[cfg(unix)]
        let process_group = Pid::from_child(&child);
        Self {
            child: Some(child),
            #[cfg(unix)]
            process_group,
        }
    }

    fn try_wait(&mut self, case: &str) -> Result<Option<ExitStatus>, PerfError> {
        let child = self
            .child
            .as_mut()
            .ok_or_else(|| PerfError::AllocationWorkerProtocol {
                case: case.to_owned(),
                detail: "worker was already reaped".to_owned(),
            })?;
        let status = child
            .try_wait()
            .map_err(|source| PerfError::AllocationWorkerWait {
                case: case.to_owned(),
                source,
            })?;
        if status.is_some() {
            #[cfg(unix)]
            let _cleanup_descendants = kill_process_group(self.process_group, Signal::KILL);
            self.child = None;
        }
        Ok(status)
    }

    fn terminate_and_reap(&mut self, case: &str) -> Result<ExitStatus, PerfError> {
        #[cfg(unix)]
        let process_group = self.process_group;
        let child = self
            .child
            .as_mut()
            .ok_or_else(|| PerfError::AllocationWorkerProtocol {
                case: case.to_owned(),
                detail: "worker was already reaped".to_owned(),
            })?;
        #[cfg(unix)]
        terminate(process_group, child);
        #[cfg(not(unix))]
        terminate(child);
        let status = child
            .wait()
            .map_err(|source| PerfError::AllocationWorkerWait {
                case: case.to_owned(),
                source,
            })?;
        self.child = None;
        Ok(status)
    }
}

#[cfg(unix)]
fn terminate(process_group: Pid, child: &mut Child) {
    let _term = kill_process_group(process_group, Signal::TERM);
    let deadline = Instant::now() + TERMINATE_GRACE;
    loop {
        match child.try_wait() {
            Ok(None) if Instant::now() < deadline => thread::sleep(POLL_INTERVAL),
            Ok(_) | Err(_) => break,
        }
    }
    // Always kill the group so a descendant that retained a capture pipe cannot outlive the
    // worker and block capture joining.
    let _kill = kill_process_group(process_group, Signal::KILL);
}

#[cfg(not(unix))]
fn terminate(child: &mut Child) {
    let _killed = child.kill();
}

impl Drop for WorkerProcess {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            #[cfg(unix)]
            {
                let _term = kill_process_group(self.process_group, Signal::TERM);
                thread::sleep(TERMINATE_GRACE);
                let _kill = kill_process_group(self.process_group, Signal::KILL);
            }
            #[cfg(not(unix))]
            {
                let _killed = child.kill();
            }
            let _reaped = child.wait();
        }
    }
}

#[derive(Default)]
struct Capture {
    bytes: Vec<u8>,
    overflowed: bool,
}

type SharedCapture = Arc<Mutex<Capture>>;

fn capture_reader(
    mut reader: impl Read + Send + 'static,
    limit: usize,
) -> (SharedCapture, JoinHandle<()>) {
    let capture = Arc::new(Mutex::new(Capture {
        bytes: Vec::with_capacity(limit.min(4096)),
        overflowed: false,
    }));
    let writer = Arc::clone(&capture);
    let thread = thread::spawn(move || {
        let mut chunk = [0_u8; 4096];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => {
                    let mut captured = writer
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let remaining = limit.saturating_sub(captured.bytes.len());
                    let retained = remaining.min(count);
                    let retained_bytes = chunk.get(..retained).unwrap_or(&[]);
                    captured.bytes.extend_from_slice(retained_bytes);
                    if retained < count {
                        captured.overflowed = true;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    });
    (capture, thread)
}

fn snapshot_capture(capture: &SharedCapture) -> Capture {
    let captured = capture
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Capture {
        bytes: captured.bytes.clone(),
        overflowed: captured.overflowed,
    }
}

fn join_capture(thread: JoinHandle<()>, case: &str, stream: &'static str) -> Result<(), PerfError> {
    thread
        .join()
        .map_err(|_| PerfError::AllocationWorkerProtocol {
            case: case.to_owned(),
            detail: format!("{stream} capture thread panicked"),
        })
}
