//! Deterministic bounded loopback provider for memory sessions.

use std::{
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use serde_json::Value;

use crate::PerfError;

pub(super) const HTTP_REQUEST_LIMIT: usize = 2 * 1024 * 1024;
pub(super) const LOCAL_API_KEY: &str = "oms-perf-memory-loopback-placeholder";
const ACCEPT_POLL: Duration = Duration::from_millis(20);

#[derive(Debug, Clone)]
pub(super) struct ExpectedRequest {
    pub(super) required_text: Vec<String>,
    pub(super) response: String,
}

pub(super) struct MemoryProvider {
    endpoint: String,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<(), String>>>,
}

impl MemoryProvider {
    pub(super) fn start(
        expected: Vec<ExpectedRequest>,
        deadline: Instant,
    ) -> Result<Self, PerfError> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|source| PerfError::operation("bind memory loopback provider", source))?;
        listener
            .set_nonblocking(true)
            .map_err(|source| PerfError::operation("configure memory loopback provider", source))?;
        let address = listener.local_addr().map_err(|source| {
            PerfError::operation("read memory loopback provider address", source)
        })?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = thread::spawn(move || serve(&listener, &expected, deadline, &thread_stop));
        Ok(Self {
            endpoint: format!("http://{address}/v1/chat/completions"),
            stop,
            thread: Some(thread),
        })
    }

    pub(super) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub(super) fn finish(mut self) -> Result<(), PerfError> {
        self.stop.store(true, Ordering::Release);
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        thread
            .join()
            .map_err(|_| PerfError::Workload {
                context: "join memory loopback provider",
                detail: "provider thread panicked".to_owned(),
            })?
            .map_err(|detail| PerfError::Workload {
                context: "validate memory provider protocol",
                detail,
            })
    }
}

impl Drop for MemoryProvider {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _joined = thread.join();
        }
    }
}

fn serve(
    listener: &TcpListener,
    expected: &[ExpectedRequest],
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<(), String> {
    if expected.is_empty() {
        while !stop.load(Ordering::Acquire) {
            if Instant::now() >= deadline {
                return Err("active-session provider reached the case deadline".to_owned());
            }
            if let Some(mut stream) = accept(listener, deadline, stop)? {
                let request = read_request(&mut stream, deadline)?;
                return Err(format!(
                    "provider request arrived before the active-session memory sample: {}",
                    request.body
                ));
            }
        }
        return Ok(());
    }

    for (index, expectation) in expected.iter().enumerate() {
        let mut stream = accept(listener, deadline, stop)?.ok_or_else(|| {
            format!(
                "provider stopped before request {} of {}",
                index + 1,
                expected.len()
            )
        })?;
        let request = read_request(&mut stream, deadline)?;
        validate_request(&request, expectation, index)?;
        write_response(&mut stream, &expectation.response, deadline)?;
    }
    Ok(())
}

fn accept(
    listener: &TcpListener,
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<Option<TcpStream>, String> {
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(None);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("deadline expired while waiting for a provider request".to_owned());
        }
        match listener.accept() {
            Ok((stream, peer)) if peer.ip().is_loopback() => {
                stream
                    .set_nonblocking(false)
                    .map_err(|error| format!("configure provider socket: {error}"))?;
                return Ok(Some(stream));
            }
            Ok((_stream, peer)) => return Err(format!("refused non-loopback peer {peer}")),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                thread::sleep(remaining.min(ACCEPT_POLL));
            }
            Err(error) => return Err(format!("accept provider request: {error}")),
        }
    }
}

#[derive(Debug)]
struct HttpRequest {
    path: String,
    authorization: Option<String>,
    body: Value,
}

fn read_request(stream: &mut TcpStream, deadline: Instant) -> Result<HttpRequest, String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err("deadline expired before reading provider request".to_owned());
    }
    stream
        .set_read_timeout(Some(remaining))
        .map_err(|error| format!("set provider read timeout: {error}"))?;
    stream
        .set_write_timeout(Some(remaining))
        .map_err(|error| format!("set provider write timeout: {error}"))?;

    let mut bytes = Vec::with_capacity(4096);
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        if let Some(index) = find_subslice(&bytes, b"\r\n\r\n") {
            break index + 4;
        }
        read_more(stream, &mut bytes, &mut chunk, deadline, "request headers")?;
    };
    let headers = std::str::from_utf8(
        bytes
            .get(..header_end)
            .ok_or_else(|| "invalid header boundary".to_owned())?,
    )
    .map_err(|error| format!("request headers were not UTF-8: {error}"))?;
    let mut lines = headers.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| "missing request line".to_owned())?;
    let mut parts = request_line.split_whitespace();
    if parts.next() != Some("POST") {
        return Err(format!("expected POST request, got {request_line}"));
    }
    let path = parts
        .next()
        .ok_or_else(|| "missing request path".to_owned())?
        .to_owned();
    if parts.next() != Some("HTTP/1.1") || parts.next().is_some() {
        return Err(format!("unexpected request line {request_line}"));
    }
    let mut content_length = None;
    let mut authorization = None;
    for line in lines.filter(|line| !line.is_empty()) {
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| format!("malformed HTTP header {line:?}"))?;
        if name.eq_ignore_ascii_case("content-length") {
            if content_length.is_some() {
                return Err("duplicate content-length header".to_owned());
            }
            content_length = Some(
                value
                    .trim()
                    .parse::<usize>()
                    .map_err(|error| format!("invalid content-length: {error}"))?,
            );
        } else if name.eq_ignore_ascii_case("authorization") {
            authorization = Some(value.trim().to_owned());
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(
                "transfer-encoding is not accepted by the deterministic provider".to_owned(),
            );
        }
    }
    let content_length = content_length.ok_or_else(|| "missing content-length".to_owned())?;
    let total = header_end
        .checked_add(content_length)
        .ok_or_else(|| "request length overflowed usize".to_owned())?;
    if total > HTTP_REQUEST_LIMIT {
        return Err(format!("request exceeded {HTTP_REQUEST_LIMIT} bytes"));
    }
    while bytes.len() < total {
        read_more(stream, &mut bytes, &mut chunk, deadline, "request body")?;
    }
    let body = serde_json::from_slice(
        bytes
            .get(header_end..total)
            .ok_or_else(|| "invalid request body boundary".to_owned())?,
    )
    .map_err(|error| format!("parse provider request JSON: {error}"))?;
    Ok(HttpRequest {
        path,
        authorization,
        body,
    })
}

fn read_more(
    stream: &mut TcpStream,
    bytes: &mut Vec<u8>,
    chunk: &mut [u8],
    deadline: Instant,
    part: &str,
) -> Result<(), String> {
    let count = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!("deadline expired while reading provider {part}"));
        }
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|error| format!("set provider {part} timeout: {error}"))?;
        match stream.read(chunk) {
            Ok(count) => break count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(format!("read provider {part}: {error}")),
        }
    };
    if count == 0 {
        return Err(format!("connection ended during provider {part}"));
    }
    let new_len = bytes
        .len()
        .checked_add(count)
        .ok_or_else(|| "request length overflowed usize".to_owned())?;
    if new_len > HTTP_REQUEST_LIMIT {
        return Err(format!("request exceeded {HTTP_REQUEST_LIMIT} bytes"));
    }
    bytes.extend_from_slice(
        chunk
            .get(..count)
            .ok_or_else(|| "socket read exceeded its buffer".to_owned())?,
    );
    Ok(())
}

fn validate_request(
    request: &HttpRequest,
    expected: &ExpectedRequest,
    index: usize,
) -> Result<(), String> {
    if request.path != "/v1/chat/completions" {
        return Err(format!(
            "request {} used unexpected path {}",
            index + 1,
            request.path
        ));
    }
    if request.authorization.as_deref() != Some(&format!("Bearer {LOCAL_API_KEY}")) {
        return Err(format!(
            "request {} had an unexpected bearer credential",
            index + 1
        ));
    }
    if request.body.get("model").and_then(Value::as_str) != Some("gpt-4o-mini") {
        return Err(format!("request {} did not select gpt-4o-mini", index + 1));
    }
    let messages = request
        .body
        .get("messages")
        .ok_or_else(|| format!("request {} had no messages", index + 1))?
        .to_string();
    for required in &expected.required_text {
        if !messages.contains(required) {
            return Err(format!(
                "request {} did not contain required deterministic text {required:?}",
                index + 1
            ));
        }
    }
    Ok(())
}

fn write_response(stream: &mut TcpStream, text: &str, deadline: Instant) -> Result<(), String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err("deadline expired before writing provider response".to_owned());
    }
    stream
        .set_write_timeout(Some(remaining))
        .map_err(|error| format!("set provider response timeout: {error}"))?;
    let content =
        serde_json::to_string(text).map_err(|error| format!("encode response text: {error}"))?;
    let body = format!(
        concat!(
            "data: {{\"id\":\"chatcmpl-memory\",\"object\":\"chat.completion.chunk\",",
            "\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",",
            "\"content\":{content}}},\"finish_reason\":null}}]}}\n\n",
            "data: {{\"id\":\"chatcmpl-memory\",\"object\":\"chat.completion.chunk\",",
            "\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\n",
            "data: [DONE]\n\n"
        ),
        content = content
    );
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )
    .and_then(|()| stream.flush())
    .map_err(|error| format!("write provider response: {error}"))
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn send(endpoint: &str, body: &Value) -> Vec<u8> {
        let address = endpoint
            .strip_prefix("http://")
            .and_then(|value| value.strip_suffix("/v1/chat/completions"))
            .expect("endpoint");
        let mut stream = TcpStream::connect(address).expect("connect");
        let body = body.to_string();
        write!(
            stream,
            "POST /v1/chat/completions HTTP/1.1\r\nAuthorization: Bearer {}\r\nContent-Length: {}\r\n\r\n{}",
            LOCAL_API_KEY,
            body.len(),
            body
        )
        .expect("request");
        let mut response = Vec::new();
        stream.read_to_end(&mut response).expect("response");
        response
    }

    #[test]
    fn provider_enforces_request_order_and_returns_unique_response() {
        let expected = vec![
            ExpectedRequest {
                required_text: vec!["PROMPT-01".to_owned()],
                response: "RESPONSE-01".to_owned(),
            },
            ExpectedRequest {
                required_text: vec!["PROMPT-02".to_owned(), "RESPONSE-01".to_owned()],
                response: "RESPONSE-02".to_owned(),
            },
        ];
        let provider = MemoryProvider::start(expected, Instant::now() + Duration::from_secs(2))
            .expect("provider");
        let first = serde_json::json!({
            "model": "gpt-4o-mini",
            "messages": [{"role": "user", "content": "PROMPT-01"}]
        });
        let first_response = send(provider.endpoint(), &first);
        assert!(String::from_utf8_lossy(&first_response).contains("RESPONSE-01"));
        let second = serde_json::json!({
            "model": "gpt-4o-mini",
            "messages": [
                {"role": "assistant", "content": "RESPONSE-01"},
                {"role": "user", "content": "PROMPT-02"}
            ]
        });
        let second_response = send(provider.endpoint(), &second);
        assert!(String::from_utf8_lossy(&second_response).contains("RESPONSE-02"));
        provider.finish().expect("valid protocol");
    }

    #[test]
    fn provider_rejects_an_out_of_order_prompt() {
        let expected = vec![ExpectedRequest {
            required_text: vec!["PROMPT-01".to_owned()],
            response: "RESPONSE-01".to_owned(),
        }];
        let provider = MemoryProvider::start(expected, Instant::now() + Duration::from_secs(2))
            .expect("provider");
        let wrong = serde_json::json!({
            "model": "gpt-4o-mini",
            "messages": [{"role": "user", "content": "PROMPT-02"}]
        });
        assert_eq!(send(provider.endpoint(), &wrong), Vec::<u8>::new());
        let error = provider.finish().expect_err("wrong prompt must fail");
        assert!(error.to_string().contains("PROMPT-01"));
    }

    #[test]
    fn request_reader_rejects_oversized_content_length_without_allocating_body() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        let client = thread::spawn(move || {
            let mut stream = TcpStream::connect(address).expect("connect");
            write!(
                stream,
                "POST /v1/chat/completions HTTP/1.1\r\nContent-Length: {HTTP_REQUEST_LIMIT}\r\n\r\n"
            )
            .expect("headers");
        });
        let (mut stream, _) = listener.accept().expect("accept");
        let error = read_request(&mut stream, Instant::now() + Duration::from_secs(1)).unwrap_err();
        assert!(error.contains("exceeded"));
        client.join().expect("client");
    }

    #[test]
    fn request_reader_checks_absolute_deadline_before_each_read() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        let _client = TcpStream::connect(address).expect("connect");
        let (mut server, _) = listener.accept().expect("accept");
        let mut bytes = Vec::new();
        let mut chunk = [0_u8; 1];
        let error = read_more(
            &mut server,
            &mut bytes,
            &mut chunk,
            Instant::now(),
            "test bytes",
        )
        .expect_err("expired absolute deadline must fail before reading");
        assert!(error.contains("deadline expired"));
    }
}
