//! Bounded loopback provider and first local-tool startup measurement.

use std::{
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::process::CommandExt as _,
    process::{Command, ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
};
use serde_json::Value;

use super::{
    fixture::{StartupFixture, tool_content, tool_file},
    process::{ProcessTree, SharedCapture, capture_reader, capture_text},
    unix::BinaryIdentity,
};
use crate::PerfError;

const CAPTURE_LIMIT: usize = 64 * 1024;
const HTTP_LIMIT: usize = 64 * 1024;
const LOCAL_API_KEY: &str = "oms-perf-loopback-placeholder";
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(25);
const CHILD_POLL_INTERVAL: Duration = Duration::from_millis(5);

pub(super) fn measure_first_tool_call(
    binary: &BinaryIdentity,
    fixture: &StartupFixture,
    timeout: Duration,
) -> Result<Duration, PerfError> {
    let mut provider = FakeProvider::start(timeout)?;
    let mut command = Command::new(&binary.path);
    command
        .arg("--json")
        .arg("run")
        .arg("Read benchmark.txt exactly once using read_file.")
        .arg("--workspace")
        .arg(&fixture.workspace)
        .arg("--data-dir")
        .arg(&fixture.data_dir)
        .args(["--provider", "openai", "--model", "gpt-4o-mini"])
        .arg("--endpoint")
        .arg(provider.endpoint())
        .args([
            "--tools",
            "files",
            "--memory",
            "off",
            "--effort",
            "off",
            "--auto-approve",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    fixture.isolate(&mut command);
    command.env("OPENAI_API_KEY", LOCAL_API_KEY);

    let started = Instant::now();
    let child = command
        .spawn()
        .map_err(|source| PerfError::operation("spawn oms-next first-tool turn", source))?;
    drop(command);
    let mut process = ProcessTree::new(child);
    let stdout = process
        .child_mut()?
        .stdout
        .take()
        .ok_or_else(|| PerfError::Workload {
            context: "capture oms-next first-tool stdout",
            detail: "stdout pipe was not available".to_owned(),
        })?;
    let stderr = process
        .child_mut()?
        .stderr
        .take()
        .ok_or_else(|| PerfError::Workload {
            context: "capture oms-next first-tool stderr",
            detail: "stderr pipe was not available".to_owned(),
        })?;
    let (stdout_capture, stdout_thread) = capture_reader(stdout, CAPTURE_LIMIT);
    let (stderr_capture, stderr_thread) = capture_reader(stderr, CAPTURE_LIMIT);

    let milestone =
        match wait_for_milestone(&mut process, &provider.milestone_rx, started + timeout) {
            Ok(milestone) => milestone,
            Err(failure) => {
                return finish_failed_tool_measurement(
                    &failure,
                    &mut process,
                    &mut provider,
                    &stdout_capture,
                    &stderr_capture,
                    stdout_thread,
                    stderr_thread,
                );
            }
        };
    let elapsed = milestone.saturating_duration_since(started);
    let remaining = timeout.saturating_sub(started.elapsed());
    let status = process.wait_or_kill(remaining)?;
    let provider_result = provider.finish();
    let _stdout_done = stdout_thread.join();
    let _stderr_done = stderr_thread.join();
    provider_result?;

    if !status.success() {
        let out = capture_text(&stdout_capture);
        let err = capture_text(&stderr_capture);
        return Err(PerfError::Workload {
            context: "run oms-next first-tool turn",
            detail: format!(
                "process exited with {status}; bounded stdout={out:?}; bounded stderr={err:?}"
            ),
        });
    }
    Ok(elapsed)
}

enum MilestoneFailure {
    ChildExited(ExitStatus),
    ChannelClosed(String),
    Deadline,
}

impl std::fmt::Display for MilestoneFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ChildExited(status) => {
                write!(
                    formatter,
                    "oms-next exited before the tool milestone with {status}"
                )
            }
            Self::ChannelClosed(error) => {
                write!(formatter, "provider milestone channel failed: {error}")
            }
            Self::Deadline => formatter.write_str("deadline expired before the tool milestone"),
        }
    }
}

fn wait_for_milestone(
    process: &mut ProcessTree,
    receiver: &mpsc::Receiver<Instant>,
    deadline: Instant,
) -> Result<Instant, MilestoneFailure> {
    loop {
        match receiver.try_recv() {
            Ok(milestone) => return Ok(milestone),
            Err(mpsc::TryRecvError::Disconnected) => {
                return Err(MilestoneFailure::ChannelClosed(
                    "sender disconnected".to_owned(),
                ));
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
        match process.try_wait() {
            Ok(Some(status)) => return Err(MilestoneFailure::ChildExited(status)),
            Ok(None) => {}
            Err(error) => return Err(MilestoneFailure::ChannelClosed(error.to_string())),
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(MilestoneFailure::Deadline);
        }
        thread::sleep(remaining.min(CHILD_POLL_INTERVAL));
    }
}

fn finish_failed_tool_measurement(
    failure: &MilestoneFailure,
    process: &mut ProcessTree,
    provider: &mut FakeProvider,
    stdout_capture: &SharedCapture,
    stderr_capture: &SharedCapture,
    stdout_thread: JoinHandle<()>,
    stderr_thread: JoinHandle<()>,
) -> Result<Duration, PerfError> {
    let status = match failure {
        MilestoneFailure::ChildExited(status) => status.to_string(),
        MilestoneFailure::ChannelClosed(_) | MilestoneFailure::Deadline => {
            process.wait_or_kill(Duration::ZERO).map_or_else(
                |error| format!("cleanup failed: {error}"),
                |value| value.to_string(),
            )
        }
    };
    let provider_detail = provider.finish().map_or_else(
        |error| error.to_string(),
        |()| "provider completed".to_owned(),
    );
    let _stdout_done = stdout_thread.join();
    let _stderr_done = stderr_thread.join();
    let out = capture_text(stdout_capture);
    let err = capture_text(stderr_capture);
    Err(PerfError::Workload {
        context: "wait for first local tool completion",
        detail: format!(
            "{failure}; child={status}; {provider_detail}; bounded stdout={out:?}; bounded stderr={err:?}"
        ),
    })
}

struct FakeProvider {
    endpoint: String,
    milestone_rx: mpsc::Receiver<Instant>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<(), String>>>,
}

impl FakeProvider {
    fn start(timeout: Duration) -> Result<Self, PerfError> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|source| PerfError::operation("bind loopback fake provider", source))?;
        listener
            .set_nonblocking(true)
            .map_err(|source| PerfError::operation("configure loopback fake provider", source))?;
        let address = listener.local_addr().map_err(|source| {
            PerfError::operation("read loopback fake provider address", source)
        })?;
        let endpoint = format!("http://{address}/v1/chat/completions");
        let (milestone_tx, milestone_rx) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            serve_fake_provider(&listener, timeout, &thread_stop, &milestone_tx)
        });
        Ok(Self {
            endpoint,
            milestone_rx,
            stop,
            thread: Some(thread),
        })
    }

    fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn finish(&mut self) -> Result<(), PerfError> {
        self.stop.store(true, Ordering::Release);
        let Some(handle) = self.thread.take() else {
            return Ok(());
        };
        handle
            .join()
            .map_err(|_| PerfError::Workload {
                context: "join loopback fake provider",
                detail: "server thread panicked".to_owned(),
            })?
            .map_err(|detail| PerfError::Workload {
                context: "validate loopback fake provider protocol",
                detail,
            })
    }
}

impl Drop for FakeProvider {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _joined = handle.join();
        }
    }
}

fn serve_fake_provider(
    listener: &TcpListener,
    timeout: Duration,
    stop: &AtomicBool,
    milestone: &mpsc::SyncSender<Instant>,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    for request_index in 0..2 {
        let mut stream = accept_loopback(listener, deadline, stop, request_index)?;
        let remaining = nonzero_remaining(deadline, "configure request socket")?;
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|error| format!("set request timeout: {error}"))?;
        stream
            .set_write_timeout(Some(remaining))
            .map_err(|error| format!("set response timeout: {error}"))?;
        let request = read_http_request(&mut stream)?;
        validate_provider_request(&request, request_index)?;
        if request_index == 0 {
            write_sse_response(&mut stream, tool_call_sse())?;
        } else {
            milestone
                .send(Instant::now())
                .map_err(|error| format!("publish tool milestone: {error}"))?;
            write_sse_response(&mut stream, final_sse())?;
        }
    }
    Ok(())
}

fn accept_loopback(
    listener: &TcpListener,
    deadline: Instant,
    stop: &AtomicBool,
    request_index: usize,
) -> Result<TcpStream, String> {
    loop {
        if stop.load(Ordering::Acquire) {
            return Err("server stopped before both requests arrived".to_owned());
        }
        let remaining =
            nonzero_remaining(deadline, &format!("wait for request {}", request_index + 1))?;
        let timeout = Timespec::try_from(remaining.min(ACCEPT_POLL_INTERVAL))
            .map_err(|error| format!("convert provider poll timeout: {error}"))?;
        let mut descriptors = [PollFd::new(listener, PollFlags::IN)];
        match poll(&mut descriptors, Some(&timeout)) {
            Ok(_) => {}
            Err(Errno::INTR) => continue,
            Err(error) => return Err(format!("poll provider listener: {error}")),
        }
        if !descriptors
            .iter()
            .any(|descriptor| descriptor.revents().intersects(PollFlags::IN))
        {
            continue;
        }
        match listener.accept() {
            Ok((stream, peer)) if peer.ip().is_loopback() => {
                return configure_loopback_request_socket(stream);
            }
            Ok((_stream, peer)) => return Err(format!("refused non-loopback peer {peer}")),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => return Err(format!("accept failed: {error}")),
        }
    }
}

fn configure_loopback_request_socket(stream: TcpStream) -> Result<TcpStream, String> {
    stream
        .set_nonblocking(false)
        .map_err(|error| format!("configure blocking request socket: {error}"))?;
    Ok(stream)
}

fn nonzero_remaining(deadline: Instant, action: &str) -> Result<Duration, String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(format!("timed out while attempting to {action}"));
    }
    Ok(remaining)
}

struct HttpRequest {
    path: String,
    authorization: Option<String>,
    body: Value,
}

fn read_http_request(stream: &mut TcpStream) -> Result<HttpRequest, String> {
    let mut bytes = Vec::with_capacity(4096);
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        if let Some(index) = find_subslice(&bytes, b"\r\n\r\n") {
            break index + 4;
        }
        let count = read_request_bytes(stream, &mut chunk, "read request headers")?;
        if count == 0 {
            return Err("connection ended before HTTP headers".to_owned());
        }
        if bytes.len().saturating_add(count) > HTTP_LIMIT {
            return Err(format!("request exceeded {HTTP_LIMIT} bytes"));
        }
        let read = chunk
            .get(..count)
            .ok_or_else(|| "reader returned more bytes than the supplied buffer".to_owned())?;
        bytes.extend_from_slice(read);
    };
    let header_bytes = bytes
        .get(..header_end)
        .ok_or_else(|| "HTTP header boundary exceeded the capture".to_owned())?;
    let headers = std::str::from_utf8(header_bytes)
        .map_err(|error| format!("request headers were not UTF-8: {error}"))?;
    let mut lines = headers.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| "missing request line".to_owned())?;
    let mut request_parts = request_line.split_whitespace();
    if request_parts.next() != Some("POST") {
        return Err(format!("expected POST, got {request_line}"));
    }
    let path = request_parts
        .next()
        .ok_or_else(|| "missing request path".to_owned())?
        .to_owned();
    let mut content_length = None;
    let mut authorization = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = Some(
                    value
                        .trim()
                        .parse::<usize>()
                        .map_err(|error| format!("invalid content-length: {error}"))?,
                );
            } else if name.eq_ignore_ascii_case("authorization") {
                authorization = Some(value.trim().to_owned());
            }
        }
    }
    let content_length = content_length.ok_or_else(|| "missing content-length".to_owned())?;
    if header_end.saturating_add(content_length) > HTTP_LIMIT {
        return Err(format!("request exceeded {HTTP_LIMIT} bytes"));
    }
    while bytes.len() < header_end + content_length {
        let count = read_request_bytes(stream, &mut chunk, "read request body")?;
        if count == 0 {
            return Err("connection ended before HTTP body".to_owned());
        }
        let remaining = header_end + content_length - bytes.len();
        let read = chunk
            .get(..count.min(remaining))
            .ok_or_else(|| "reader returned more bytes than the supplied buffer".to_owned())?;
        bytes.extend_from_slice(read);
    }
    let body_end = header_end + content_length;
    let body_bytes = bytes
        .get(header_end..body_end)
        .ok_or_else(|| "HTTP body boundary exceeded the capture".to_owned())?;
    let body = serde_json::from_slice(body_bytes)
        .map_err(|error| format!("parse request JSON: {error}"))?;
    Ok(HttpRequest {
        path,
        authorization,
        body,
    })
}

fn read_request_bytes(
    stream: &mut TcpStream,
    buffer: &mut [u8],
    context: &str,
) -> Result<usize, String> {
    loop {
        match stream.read(buffer) {
            Ok(count) => return Ok(count),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(format!("{context}: {error}")),
        }
    }
}

fn validate_provider_request(request: &HttpRequest, index: usize) -> Result<(), String> {
    if request.path != "/v1/chat/completions" {
        return Err(format!("unexpected request path {}", request.path));
    }
    if request.authorization.as_deref() != Some(&format!("Bearer {LOCAL_API_KEY}")) {
        return Err("missing or unexpected fake bearer credential".to_owned());
    }
    if request.body.get("model").and_then(Value::as_str) != Some("gpt-4o-mini") {
        return Err("request did not select gpt-4o-mini".to_owned());
    }
    let body = request.body.to_string();
    if index == 0 {
        if !body.contains("read_file") || !body.contains(tool_file()) {
            return Err(
                "first request did not expose read_file and the deterministic prompt".to_owned(),
            );
        }
    } else if !body.contains(tool_content())
        || !(body.contains("\"role\":\"tool\"") || body.contains("tool_call_id"))
    {
        return Err("second request did not contain the completed local tool result".to_owned());
    }
    Ok(())
}

fn write_sse_response(stream: &mut TcpStream, body: &str) -> Result<(), String> {
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )
    .map_err(|error| format!("write fake provider response: {error}"))?;
    stream
        .flush()
        .map_err(|error| format!("flush fake provider response: {error}"))
}

fn tool_call_sse() -> &'static str {
    concat!(
        "data: {\"id\":\"chatcmpl-perf-tool\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call-perf-read-1\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"root_handle\\\":\\\"workspace\\\",\\\"path\\\":\\\"benchmark.txt\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chatcmpl-perf-tool\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n"
    )
}

fn final_sse() -> &'static str {
    concat!(
        "data: {\"id\":\"chatcmpl-perf-final\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Local tool completed.\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chatcmpl-perf-final\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    )
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt as _, thread};

    use super::*;

    #[test]
    fn fake_provider_validates_tool_protocol_and_publishes_completion() {
        let mut provider = FakeProvider::start(Duration::from_secs(2)).expect("server");
        let first = serde_json::json!({
            "model": "gpt-4o-mini",
            "messages": [{"role": "user", "content": "Read benchmark.txt"}],
            "tools": [{"type": "function", "function": {"name": "read_file"}}]
        });
        send_test_request(provider.endpoint(), &first);
        let second = serde_json::json!({
            "model": "gpt-4o-mini",
            "messages": [{"role": "tool", "tool_call_id": "call-perf-read-1", "content": tool_content()}]
        });
        send_test_request(provider.endpoint(), &second);
        provider
            .milestone_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("tool completion milestone");
        provider.finish().expect("valid protocol");
    }

    #[test]
    fn provider_parses_delayed_split_request_from_nonblocking_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let address = listener.local_addr().expect("listener address");
        let client = thread::spawn(move || {
            let mut stream = TcpStream::connect(address).expect("connect fake provider");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .expect("client timeout");
            thread::sleep(Duration::from_millis(25));
            let body = serde_json::json!({
                "model": "gpt-4o-mini",
                "messages": [{"role": "user", "content": "Read benchmark.txt"}],
                "tools": [{"type": "function", "function": {"name": "read_file"}}]
            })
            .to_string();
            let headers = format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {LOCAL_API_KEY}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream
                .write_all(headers.as_bytes())
                .expect("write request headers");
            let split = body.len() / 2;
            stream
                .write_all(&body.as_bytes()[..split])
                .expect("write first body fragment");
            thread::sleep(Duration::from_millis(25));
            stream
                .write_all(&body.as_bytes()[split..])
                .expect("write second body fragment");
            let mut response = Vec::new();
            stream.read_to_end(&mut response).expect("read response");
            assert!(response.starts_with(b"HTTP/1.1 200 OK"));
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        let (stream, peer) = loop {
            match listener.accept() {
                Ok(accepted) => break accepted,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "accept timed out");
                    thread::yield_now();
                }
                Err(error) => panic!("accept failed: {error}"),
            }
        };
        stream
            .set_nonblocking(true)
            .expect("emulate inherited nonblocking mode");
        let mut stream =
            configure_loopback_request_socket(stream).expect("configure blocking request socket");
        assert!(peer.ip().is_loopback());
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("server read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .expect("server write timeout");
        let request = read_http_request(&mut stream).expect("parse split request");
        validate_provider_request(&request, 0).expect("validate split request");
        write_sse_response(&mut stream, tool_call_sse()).expect("write response");
        drop(stream);
        client.join().expect("client thread");
    }

    #[test]
    fn expired_deadline_is_rejected_before_socket_timeout_configuration() {
        let deadline = Instant::now()
            .checked_sub(Duration::from_millis(1))
            .expect("past instant");
        let error = nonzero_remaining(deadline, "configure request socket").expect_err("expired");
        assert!(error.contains("timed out"));
    }

    #[test]
    fn child_failure_reports_provider_and_bounded_process_diagnostics() {
        let fixture = StartupFixture::new("diagnostics").expect("fixture");
        let script = fixture.workspace.join("failing-oms-next");
        fs::write(
            &script,
            "#!/bin/sh\necho child-out\necho child-err >&2\nexit 9\n",
        )
        .expect("script");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).expect("permissions");
        let binary = BinaryIdentity { path: script };
        let error = measure_first_tool_call(&binary, &fixture, Duration::from_secs(1))
            .expect_err("child failure");
        let detail = error.to_string();
        assert!(detail.contains("child-out"), "{detail}");
        assert!(detail.contains("child-err"), "{detail}");
        assert!(detail.contains("provider"), "{detail}");
        assert!(
            detail.contains("exited before the tool milestone"),
            "{detail}"
        );
    }

    fn send_test_request(endpoint: &str, body: &Value) {
        let address = endpoint
            .strip_prefix("http://")
            .and_then(|value| value.strip_suffix("/v1/chat/completions"))
            .expect("test endpoint");
        let mut stream = TcpStream::connect(address).expect("connect fake provider");
        let body = body.to_string();
        write!(
            stream,
            "POST /v1/chat/completions HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {LOCAL_API_KEY}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .expect("write request");
        let mut response = Vec::new();
        stream.read_to_end(&mut response).expect("read response");
        assert!(response.starts_with(b"HTTP/1.1 200 OK"));
    }
}
