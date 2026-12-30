//! Bounded child-process cleanup and output capture for startup measurements.

use std::{
    collections::VecDeque,
    io::Read,
    process::{Child, ExitStatus},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use rustix::process::{Pid, Signal, kill_process_group};

use crate::PerfError;

const REAP_POLL_INTERVAL: Duration = Duration::from_millis(10);
const TERMINATE_GRACE: Duration = Duration::from_millis(250);

pub(crate) struct ProcessTree {
    child: Option<Child>,
    process_group: Pid,
}

impl ProcessTree {
    pub(crate) fn new(child: Child) -> Self {
        let process_group = Pid::from_child(&child);
        Self {
            child: Some(child),
            process_group,
        }
    }

    pub(crate) fn child_mut(&mut self) -> Result<&mut Child, PerfError> {
        self.child.as_mut().ok_or_else(|| PerfError::Workload {
            context: "access oms-next process",
            detail: "process was already reaped".to_owned(),
        })
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn pid(&self) -> Result<u32, PerfError> {
        self.child
            .as_ref()
            .map(Child::id)
            .ok_or_else(|| PerfError::Workload {
                context: "identify oms-next process",
                detail: "process was already reaped".to_owned(),
            })
    }

    pub(crate) fn try_wait(&mut self) -> Result<Option<ExitStatus>, PerfError> {
        let Some(child) = self.child.as_mut() else {
            return Ok(None);
        };
        let status = child
            .try_wait()
            .map_err(|source| PerfError::operation("poll oms-next process", source))?;
        if status.is_some() {
            self.child = None;
        }
        Ok(status)
    }

    pub(crate) fn wait_or_kill(&mut self, grace: Duration) -> Result<ExitStatus, PerfError> {
        if self.child.is_none() {
            return Err(PerfError::Workload {
                context: "wait for oms-next process",
                detail: "process was already reaped".to_owned(),
            });
        }
        if let Some(status) = self.wait_until(Instant::now() + grace)? {
            return Ok(status);
        }
        self.kill_and_reap()
    }

    fn wait_until(&mut self, deadline: Instant) -> Result<Option<ExitStatus>, PerfError> {
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(Some(status));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            thread::sleep(remaining.min(REAP_POLL_INTERVAL));
        }
    }

    fn kill_and_reap(&mut self) -> Result<ExitStatus, PerfError> {
        if self.child.is_none() {
            return Err(PerfError::Workload {
                context: "terminate oms-next process tree",
                detail: "process was already reaped".to_owned(),
            });
        }
        let _term = kill_process_group(self.process_group, Signal::TERM);
        if let Some(status) = self.wait_until(Instant::now() + TERMINATE_GRACE)? {
            return Ok(status);
        }
        let _kill = kill_process_group(self.process_group, Signal::KILL);
        let child = self.child.as_mut().ok_or_else(|| PerfError::Workload {
            context: "reap killed oms-next process",
            detail: "process was already reaped".to_owned(),
        })?;
        let status = child
            .wait()
            .map_err(|source| PerfError::operation("reap killed oms-next process", source))?;
        self.child = None;
        Ok(status)
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        if self.child.is_some() {
            let _cleanup = self.kill_and_reap();
        }
    }
}

pub(super) struct BoundedBuffer {
    bytes: VecDeque<u8>,
    limit: usize,
    discarded: usize,
}

impl BoundedBuffer {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            bytes: VecDeque::with_capacity(limit),
            limit,
            discarded: 0,
        }
    }

    pub(super) fn push(&mut self, byte: u8) {
        if self.limit == 0 {
            self.discarded = self.discarded.saturating_add(1);
            return;
        }
        if self.bytes.len() == self.limit {
            let _oldest = self.bytes.pop_front();
            self.discarded = self.discarded.saturating_add(1);
        }
        self.bytes.push_back(byte);
    }

    pub(super) fn extend(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.push(byte);
        }
    }

    pub(super) fn to_vec(&self) -> Vec<u8> {
        self.bytes.iter().copied().collect()
    }
}

pub(super) type SharedCapture = Arc<Mutex<BoundedBuffer>>;

pub(super) fn capture_reader(
    reader: impl Read + Send + 'static,
    limit: usize,
) -> (SharedCapture, JoinHandle<()>) {
    let capture = Arc::new(Mutex::new(BoundedBuffer::new(limit)));
    let shared = Arc::clone(&capture);
    let handle = thread::spawn(move || {
        let mut reader = reader;
        let mut chunk = [0_u8; 4096];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => {
                    let Some(read) = chunk.get(..count) else {
                        break;
                    };
                    shared
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .extend(read);
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    });
    (capture, handle)
}

pub(super) fn capture_text(capture: &Mutex<BoundedBuffer>) -> String {
    let bytes = capture
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .to_vec();
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use std::{
        process::{Command, Stdio},
        time::Duration,
    };

    use rustix::{io::Errno, process::test_kill_process};

    use super::*;

    #[test]
    fn bounded_capture_keeps_only_the_tail() {
        let mut capture = BoundedBuffer::new(4);
        capture.extend(b"abcdef");
        assert_eq!(capture.to_vec(), b"cdef");
        assert_eq!(capture.discarded, 2);
    }

    #[test]
    fn process_tree_timeout_reaps_the_direct_child_portably() {
        let mut command = Command::new("sh");
        command
            .args(["-c", "sleep 60 & wait"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let child = command.spawn().expect("spawn process tree");
        let pid = Pid::from_child(&child);
        let mut tree = ProcessTree::new(child);
        let status = tree
            .wait_or_kill(Duration::from_millis(20))
            .expect("kill and reap tree");
        assert!(!status.success());
        assert!(matches!(test_kill_process(pid), Err(Errno::SRCH)));
    }
}
