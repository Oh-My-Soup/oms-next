//! A model for tests that gives every prompt the same answer.

use std::{
    io::{self, BufRead as _, BufReader, Read as _, Write as _},
    net::{TcpListener, TcpStream},
    thread,
};

use serde_json::json;

/// What the model answers to every prompt.
pub(crate) const ANSWER: &str = "The answer is 42.";

/// Answer the requests of the Ollama client until the test ends. Returns the address.
pub(crate) fn serve_answers() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    thread::spawn(move || {
        for stream in listener.incoming() {
            answer(stream.unwrap()).unwrap();
        }
    });
    address
}

fn answer(mut stream: TcpStream) -> io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut content_length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        if line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap();
            }
        }
    }
    let mut request = vec![0; content_length];
    reader.read_exact(&mut request)?;
    let text = json!({
        "model": "first",
        "message": { "role": "assistant", "content": ANSWER },
        "done": false,
    });
    let end = json!({
        "model": "first",
        "message": { "role": "assistant", "content": "" },
        "done": true,
        "done_reason": "stop",
        "prompt_eval_count": 30,
        "eval_count": 5,
    });
    let body = format!("{text}\n{end}\n");
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}
