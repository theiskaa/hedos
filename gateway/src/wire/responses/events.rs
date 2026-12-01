//! Encoding a reply as a Responses object, whole or as its SSE event grammar.
//!
//! A reply is a list of output items: a `message` for visible text, a
//! `reasoning` item for reasoning the runtime separated out, and one
//! `function_call` (or `custom_tool_call`) per tool call. A stream opens each
//! item, sends its deltas, and closes it before the next one opens, and it
//! always ends in one terminal event: `response.completed`,
//! `response.incomplete`, or `response.failed`. Codex fails a turn whose stream
//! closes without one.

use std::collections::BTreeSet;

use kernel::capabilities::{GenerationStats, ToolCall};
use kernel::records::JsonValue;
use serde_json::{Value, json};

use super::CUSTOM_INPUT;

/// The item being streamed while its deltas arrive.
#[derive(Debug, Clone, PartialEq)]
enum Open {
    Message { id: String, text: String },
    Reasoning { id: String, text: String },
}

/// A reply being built, chunk by chunk, into output items and the events that
/// announce them. The unary path feeds it the same way and ignores the events.
#[derive(Debug, Clone)]
pub struct ResponseStream {
    id: String,
    model: String,
    created_at: i64,
    custom_tools: BTreeSet<String>,
    sequence: u64,
    output: Vec<Value>,
    open: Option<Open>,
}

impl ResponseStream {
    /// A reply `id` from `model`, created at `created_at` (Unix seconds).
    /// Calls to a tool in `custom_tools` go out as `custom_tool_call` items.
    pub fn new(id: &str, model: &str, created_at: i64, custom_tools: BTreeSet<String>) -> Self {
        Self {
            id: id.to_owned(),
            model: model.to_owned(),
            created_at,
            custom_tools,
            sequence: 0,
            output: Vec::new(),
            open: None,
        }
    }

    /// The opening `response.created` and `response.in_progress` events.
    pub fn start(&mut self) -> Vec<u8> {
        let response = self.response("in_progress", None, None);
        let mut frames = self.event("response.created", json!({ "response": response }));
        frames.extend(self.event("response.in_progress", json!({ "response": response })));
        frames
    }

    /// Visible text, opening a message item when none is open.
    pub fn text(&mut self, delta: &str) -> Vec<u8> {
        let mut frames = Vec::new();
        if !matches!(self.open, Some(Open::Message { .. })) {
            frames.extend(self.close());
            let id = self.item_id("msg");
            frames.extend(self.added(message_item(&id, "in_progress", None)));
            frames.extend(self.item_event(
                "response.content_part.added",
                &id,
                json!({ "content_index": 0, "part": output_text("") }),
            ));
            self.open = Some(Open::Message {
                id,
                text: String::new(),
            });
        }
        let Some(Open::Message { id, text }) = &mut self.open else {
            return frames;
        };
        text.push_str(delta);
        let id = id.clone();
        frames.extend(self.item_event(
            "response.output_text.delta",
            &id,
            json!({ "content_index": 0, "delta": delta, "logprobs": [] }),
        ));
        frames
    }

    /// Reasoning text, opening a reasoning item when none is open.
    pub fn reasoning(&mut self, delta: &str) -> Vec<u8> {
        let mut frames = Vec::new();
        if !matches!(self.open, Some(Open::Reasoning { .. })) {
            frames.extend(self.close());
            let id = self.item_id("rs");
            frames.extend(self.added(reasoning_item(&id, None)));
            self.open = Some(Open::Reasoning {
                id,
                text: String::new(),
            });
        }
        let Some(Open::Reasoning { id, text }) = &mut self.open else {
            return frames;
        };
        text.push_str(delta);
        let id = id.clone();
        frames.extend(self.item_event(
            "response.reasoning_text.delta",
            &id,
            json!({ "content_index": 0, "delta": delta }),
        ));
        frames
    }

    /// A complete tool call, as one item opened and closed at once.
    pub fn tool_call(&mut self, call: &ToolCall) -> Vec<u8> {
        let mut frames = self.close();
        if self.custom_tools.contains(&call.name) {
            let id = self.item_id("ctc");
            let input = custom_input(&call.arguments);
            frames.extend(self.added(custom_call_item(&id, "in_progress", call, "")));
            frames.extend(self.item_event(
                "response.custom_tool_call_input.delta",
                &id,
                json!({ "delta": input }),
            ));
            frames.extend(self.item_event(
                "response.custom_tool_call_input.done",
                &id,
                json!({ "input": input }),
            ));
            frames.extend(self.done(custom_call_item(&id, "completed", call, &input)));
        } else {
            let id = self.item_id("fc");
            let arguments = encoded_arguments(&call.arguments);
            frames.extend(self.added(function_call_item(&id, "in_progress", call, "")));
            frames.extend(self.item_event(
                "response.function_call_arguments.delta",
                &id,
                json!({ "delta": arguments }),
            ));
            frames.extend(self.item_event(
                "response.function_call_arguments.done",
                &id,
                json!({ "name": call.name, "arguments": arguments }),
            ));
            frames.extend(self.done(function_call_item(&id, "completed", call, &arguments)));
        }
        frames
    }

    /// Close the open item and send the terminal event for a run that ended
    /// with `stats`: `response.incomplete` when it ran out of tokens without
    /// calling a tool, `response.completed` otherwise.
    pub fn finish(&mut self, stats: Option<&GenerationStats>) -> Vec<u8> {
        let mut frames = self.close();
        let (kind, response) = self.terminal(stats);
        frames.extend(self.event(kind, json!({ "response": response })));
        frames
    }

    /// Close the open item and send `response.failed` carrying `code` and
    /// `message`.
    pub fn failed(&mut self, code: &str, message: &str) -> Vec<u8> {
        let mut frames = self.close();
        let error = json!({ "code": code, "message": message });
        let response = self.response("failed", None, Some(error));
        frames.extend(self.event("response.failed", json!({ "response": response })));
        frames
    }

    /// The whole reply as one response object, for the unary path: the open
    /// item closed and the status set as [`finish`](Self::finish) would.
    pub fn into_response(mut self, stats: Option<&GenerationStats>) -> Value {
        self.close();
        self.terminal(stats).1
    }

    /// The terminal event's type and response for a run that ended with
    /// `stats`.
    fn terminal(&self, stats: Option<&GenerationStats>) -> (&'static str, Value) {
        let called = self.output.iter().any(|item| {
            matches!(
                item["type"].as_str(),
                Some("function_call") | Some("custom_tool_call")
            )
        });
        let ran_out =
            stats.and_then(|stats| stats.finish_reason.as_deref()) == Some("length") && !called;
        if ran_out {
            let mut response = self.response("incomplete", stats, None);
            response["incomplete_details"] = json!({ "reason": "max_output_tokens" });
            ("response.incomplete", response)
        } else {
            (
                "response.completed",
                self.response("completed", stats, None),
            )
        }
    }

    /// Close the open item, if any, with its closing events.
    fn close(&mut self) -> Vec<u8> {
        match self.open.take() {
            None => Vec::new(),
            Some(Open::Message { id, text }) => {
                let mut frames = self.item_event(
                    "response.output_text.done",
                    &id,
                    json!({ "content_index": 0, "text": text, "logprobs": [] }),
                );
                frames.extend(self.item_event(
                    "response.content_part.done",
                    &id,
                    json!({ "content_index": 0, "part": output_text(&text) }),
                ));
                frames.extend(self.done(message_item(&id, "completed", Some(&text))));
                frames
            }
            Some(Open::Reasoning { id, text }) => {
                let mut frames = self.item_event(
                    "response.reasoning_text.done",
                    &id,
                    json!({ "content_index": 0, "text": text }),
                );
                frames.extend(self.done(reasoning_item(&id, Some(&text))));
                frames
            }
        }
    }

    /// The `response.output_item.added` event for `item`, at the next index.
    fn added(&mut self, item: Value) -> Vec<u8> {
        let index = self.output.len();
        self.event(
            "response.output_item.added",
            json!({ "output_index": index, "item": item }),
        )
    }

    /// The `response.output_item.done` event for `item`, which joins the
    /// output.
    fn done(&mut self, item: Value) -> Vec<u8> {
        let index = self.output.len();
        let frames = self.event(
            "response.output_item.done",
            json!({ "output_index": index, "item": item }),
        );
        self.output.push(item);
        frames
    }

    /// An event about the item `id` at the next output index.
    fn item_event(&mut self, kind: &str, id: &str, mut fields: Value) -> Vec<u8> {
        fields["item_id"] = json!(id);
        fields["output_index"] = json!(self.output.len());
        self.event(kind, fields)
    }

    /// One SSE frame: the type in the `event:` line and in the payload, and
    /// the next sequence number.
    fn event(&mut self, kind: &str, mut fields: Value) -> Vec<u8> {
        fields["type"] = json!(kind);
        fields["sequence_number"] = json!(self.sequence);
        self.sequence += 1;
        format!(
            "event: {kind}\ndata: {}\n\n",
            serde_json::to_string(&fields).unwrap_or_else(|_| "{}".to_owned())
        )
        .into_bytes()
    }

    /// An id for the next output item, unique within this reply.
    fn item_id(&self, prefix: &str) -> String {
        let suffix = self.id.strip_prefix("resp_").unwrap_or(&self.id);
        format!("{prefix}_{suffix}_{}", self.output.len())
    }

    /// The response object as it stands.
    fn response(
        &self,
        status: &str,
        stats: Option<&GenerationStats>,
        error: Option<Value>,
    ) -> Value {
        let mut response = json!({
            "id": self.id,
            "object": "response",
            "created_at": self.created_at,
            "status": status,
            "error": error,
            "incomplete_details": Value::Null,
            "model": self.model,
            "output": self.output,
        });
        if status != "in_progress" {
            response["usage"] = usage(stats);
        }
        response
    }
}

/// The `usage` object.
fn usage(stats: Option<&GenerationStats>) -> Value {
    let input = stats.and_then(|stats| stats.prompt_tokens).unwrap_or(0);
    let output = stats.and_then(|stats| stats.completion_tokens).unwrap_or(0);
    json!({
        "input_tokens": input,
        "input_tokens_details": { "cached_tokens": 0 },
        "output_tokens": output,
        "output_tokens_details": { "reasoning_tokens": 0 },
        "total_tokens": input + output,
    })
}

fn output_text(text: &str) -> Value {
    json!({ "type": "output_text", "text": text, "annotations": [] })
}

fn message_item(id: &str, status: &str, text: Option<&str>) -> Value {
    let content = match text {
        Some(text) => json!([output_text(text)]),
        None => json!([]),
    };
    json!({
        "id": id,
        "type": "message",
        "status": status,
        "role": "assistant",
        "content": content,
    })
}

fn reasoning_item(id: &str, text: Option<&str>) -> Value {
    let content = match text {
        Some(text) => json!([{ "type": "reasoning_text", "text": text }]),
        None => json!([]),
    };
    json!({ "id": id, "type": "reasoning", "summary": [], "content": content })
}

fn function_call_item(id: &str, status: &str, call: &ToolCall, arguments: &str) -> Value {
    json!({
        "id": id,
        "type": "function_call",
        "status": status,
        "call_id": call.id,
        "name": call.name,
        "arguments": arguments,
    })
}

fn custom_call_item(id: &str, status: &str, call: &ToolCall, input: &str) -> Value {
    json!({
        "id": id,
        "type": "custom_tool_call",
        "status": status,
        "call_id": call.id,
        "name": call.name,
        "input": input,
    })
}

/// A function call's arguments as the JSON-encoded string the wire carries.
fn encoded_arguments(arguments: &JsonValue) -> String {
    serde_json::to_string(arguments).unwrap_or_else(|_| "{}".to_owned())
}

/// A custom tool call's raw input: the one string argument it was offered
/// through, or, when a model answered with some other shape, its arguments as
/// JSON so nothing it said is lost.
fn custom_input(arguments: &JsonValue) -> String {
    match arguments {
        JsonValue::Object(fields) => match fields.get(CUSTOM_INPUT) {
            Some(JsonValue::String(input)) if fields.len() == 1 => input.clone(),
            _ => encoded_arguments(&JsonValue::Object(fields.clone())),
        },
        JsonValue::String(input) => input.clone(),
        other => encoded_arguments(other),
    }
}

#[cfg(test)]
mod tests;
