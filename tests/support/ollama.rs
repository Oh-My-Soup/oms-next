//! A model for tests that gives every prompt the same answer.

use serde_json::json;

use super::ollama_server::{send_message, serve};

/// What the model answers to every prompt.
pub(crate) const ANSWER: &str = "The answer is 42.";

/// Answer the requests of the Ollama client until the test ends. Returns the address.
pub(crate) fn serve_answers() -> String {
    let answer = json!({ "role": "assistant", "content": ANSWER });
    serve(move |stream, _| send_message(stream, &answer))
}
