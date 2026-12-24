//! Speaks the protocol of an Ollama server for a test that decides what the model answers.

use std::{
    io::{self, BufRead as _, BufReader, Read as _, Write as _},
    net::{TcpListener, TcpStream},
    thread,
};

use serde_json::{Value, json};

/// Give every request to `answer`, each on a thread of its own, until the test ends. Returns the
/// address.
pub(crate) fn serve(
    answer: impl Fn(&mut TcpStream, Value) -> io::Result<()> + Clone + Send + 'static,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    thread::spawn(move || {
        for stream in listener.incoming() {
            let (mut stream, answer) = (stream.unwrap(), answer.clone());
            thread::spawn(move || {
                let request = read_request(&stream)?;
                answer(&mut stream, request)
            });
        }
    });
    address
}

fn read_request(stream: &TcpStream) -> io::Result<Value> {
    let mut reader = BufReader::new(stream);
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
    Ok(serde_json::from_slice(&request)?)
}

/// Send a whole message of the model.
pub(crate) fn send_message(stream: &mut TcpStream, message: &Value) -> io::Result<()> {
    let text = json!({ "model": "first", "message": message, "done": false });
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
