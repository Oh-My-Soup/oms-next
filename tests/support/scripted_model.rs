//! A model for tests that does what a script says, for the main agent and for its subagents.

use std::{
    io::{self, Read as _, Write as _},
    net::TcpStream,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use super::ollama_server::{send_message, serve};

/// Longest wait for something that the program has to do.
const TIME_LIMIT: Duration = Duration::from_secs(20);

/// What the model does with a request.
pub(crate) enum Reply {
    Text(String),
    /// Call these tools with these arguments.
    Call(Vec<(&'static str, Value)>),
    /// Begin to answer, and go on until the program does not want to hear any more.
    Hang,
}

impl Reply {
    pub(crate) fn text(text: &str) -> Self {
        Self::Text(text.to_owned())
    }

    pub(crate) fn call(tool: &'static str, arguments: Value) -> Self {
        Self::Call(vec![(tool, arguments)])
    }
}

/// What a session has sent to the model.
#[derive(Debug, Clone)]
pub(crate) struct Request(Value);

impl Request {
    fn messages(&self) -> &[Value] {
        self.0["messages"].as_array().unwrap()
    }

    /// The system instructions.
    pub(crate) fn instructions(&self) -> &str {
        let first = &self.messages()[0];
        assert_eq!(first["role"], "system");
        first["content"].as_str().unwrap()
    }

    /// The name of the subagent that asks. `None` for the main agent.
    pub(crate) fn subagent(&self) -> Option<&str> {
        let (_, rest) = self.instructions().split_once("You are the subagent `")?;
        rest.split_once('`').map(|(name, _)| name)
    }

    /// The last message: what the user or another agent has written, or the output of a tool.
    pub(crate) fn last(&self) -> &str {
        self.messages().last().unwrap()["content"].as_str().unwrap()
    }

    /// The outputs of all tools so far.
    pub(crate) fn outputs(&self) -> Vec<&str> {
        self.messages()
            .iter()
            .filter(|message| message["role"] == "tool")
            .map(|message| message["content"].as_str().unwrap())
            .collect()
    }

    /// The names of the tools that the session has.
    pub(crate) fn tools(&self) -> Vec<&str> {
        let tools = self.0["tools"].as_array().map_or(&[][..], Vec::as_slice);
        tools
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect()
    }
}

#[derive(Default)]
struct Seen {
    requests: Vec<Request>,
    /// How many answers the program has stopped.
    stopped: usize,
}

/// The model and what it was asked.
#[derive(Clone)]
pub(crate) struct ScriptedModel {
    seen: Arc<(Mutex<Seen>, Condvar)>,
    pub(crate) address: String,
}

impl ScriptedModel {
    pub(crate) fn start(script: impl Fn(&Request) -> Reply + Send + Sync + 'static) -> Self {
        let seen = Arc::<(Mutex<Seen>, Condvar)>::default();
        let (script, shared) = (Arc::new(script), Arc::clone(&seen));
        let address = serve(move |stream, request| {
            let request = Request(request);
            let reply = script(&request);
            let note = |change: &dyn Fn(&mut Seen)| {
                change(&mut shared.0.lock().unwrap());
                shared.1.notify_all();
            };
            note(&|seen| seen.requests.push(request.clone()));
            match reply {
                Reply::Text(text) => {
                    send_message(stream, &json!({ "role": "assistant", "content": text }))
                }
                Reply::Call(calls) => {
                    let calls: Vec<_> = calls
                        .into_iter()
                        .map(|(name, arguments)| {
                            json!({ "function": { "name": name, "arguments": arguments } })
                        })
                        .collect();
                    let message =
                        json!({ "role": "assistant", "content": "", "tool_calls": calls });
                    send_message(stream, &message)
                }
                Reply::Hang => {
                    hang(stream)?;
                    note(&|seen| seen.stopped += 1);
                    Ok(())
                }
            }
        });
        Self { seen, address }
    }

    /// All requests until now.
    pub(crate) fn requests(&self) -> Vec<Request> {
        self.seen.0.lock().unwrap().requests.clone()
    }

    /// The requests of one subagent.
    pub(crate) fn requests_of(&self, subagent: &str) -> Vec<Request> {
        let mut requests = self.requests();
        requests.retain(|request| request.subagent() == Some(subagent));
        requests
    }

    /// Wait until the program has stopped so many answers.
    pub(crate) fn wait_until_stopped(&self, count: usize) {
        let deadline = Instant::now() + TIME_LIMIT;
        let mut seen = self.seen.0.lock().unwrap();
        while seen.stopped < count {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "the answer goes on");
            seen = self.seen.1.wait_timeout(seen, left).unwrap().0;
        }
    }
}

/// Begin an answer, and wait until the other side closes the connection.
fn hang(stream: &mut TcpStream) -> io::Result<()> {
    let start = json!({
        "model": "first",
        "message": { "role": "assistant", "content": "Let me see" },
        "done": false,
    });
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n{start}\n"
    )?;
    stream.flush()?;
    // Both an end and an error mean that nobody is there any more.
    while matches!(stream.read(&mut [0; 64]), Ok(count) if count > 0) {}
    Ok(())
}
