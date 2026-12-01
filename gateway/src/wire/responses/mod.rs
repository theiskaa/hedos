//! Decoding an OpenAI Responses `/v1/responses` request into the kernel's chat
//! model. [`events`] encodes the reply.
//!
//! Like the Anthropic surface, unknown top-level keys are ignored rather than
//! rejected. Codex sends fields only a hosted service acts on (`store`,
//! `include`, `prompt_cache_key`, `client_metadata`, `reasoning`) to every
//! provider, and adds new ones between releases. What would change the meaning
//! of a request is refused instead: the gateway keeps no responses, so a
//! request that leans on a stored one (`previous_response_id`, `conversation`,
//! an `item_reference`) would silently lose its context.

pub mod events;

use std::collections::{BTreeMap, BTreeSet};

use kernel::capabilities::{ChatMessage, ChatRole, ToolCall, ToolSpec};
use kernel::records::JsonValue;

use crate::error::{GatewayError, GatewayErrorKind};
use crate::wire::openai::decode_image_data_uri;
use crate::wire::param_decoding;

/// A decoded Responses request.
#[derive(Debug, Clone, PartialEq)]
pub struct ResponsesRequest {
    /// The requested model id or alias.
    pub model: String,
    /// The conversation so far, with `instructions` folded in first.
    pub messages: Vec<ChatMessage>,
    /// Whether the response should stream as SSE.
    pub stream: bool,
    /// The honored sampling parameters, keyed by the kernel's wire names.
    pub sampling: BTreeMap<String, JsonValue>,
    /// The tools the model may call. Already cleared when the request said
    /// `tool_choice: "none"`.
    pub tools: Vec<ToolSpec>,
    /// The `tool_choice` directive in the kernel's (chat-completions) form.
    /// `None` for absent, `auto`, or `none` (which clears `tools` instead).
    pub tool_choice: Option<JsonValue>,
    /// The tools declared `custom`: their calls go back out as
    /// `custom_tool_call` items carrying the raw `input` string.
    pub custom_tools: BTreeSet<String>,
}

/// The single argument a `custom` tool is offered to the model through.
/// Freeform tools take one string; the model sees a function whose only
/// parameter is that string.
pub const CUSTOM_INPUT: &str = "input";

fn bad_request(message: impl Into<String>) -> GatewayError {
    GatewayError::new(GatewayErrorKind::BadRequest, message)
}

/// Decode a Responses request from its JSON object body. Takes the body by
/// value: it may carry large base64 images that should not be cloned.
pub fn decode_responses_request(
    body: BTreeMap<String, JsonValue>,
) -> Result<ResponsesRequest, GatewayError> {
    let model = body
        .get("model")
        .and_then(JsonValue::as_str)
        .filter(|model| !model.is_empty())
        .ok_or_else(|| bad_request("model is required"))?
        .to_owned();

    for stateful in ["previous_response_id", "conversation"] {
        if body
            .get(stateful)
            .is_some_and(|value| *value != JsonValue::Null)
        {
            return Err(stateless(stateful));
        }
    }

    let mut messages = Vec::new();
    if let Some(instructions) = body
        .get("instructions")
        .and_then(JsonValue::as_str)
        .filter(|text| !text.is_empty())
    {
        messages.push(ChatMessage::new(ChatRole::System, instructions));
    }
    match body.get("input") {
        Some(JsonValue::String(text)) => messages.push(ChatMessage::new(ChatRole::User, text)),
        Some(JsonValue::Array(items)) => {
            for item in items {
                decode_item(item, &mut messages)?;
            }
        }
        _ => return Err(bad_request("input must be a string or an array of items")),
    }
    if messages.is_empty() {
        return Err(bad_request("input is required"));
    }

    let (mut tools, custom_tools) = decode_tools(body.get("tools"));
    let tool_choice = decode_tool_choice(body.get("tool_choice"), &mut tools);

    Ok(ResponsesRequest {
        model,
        messages,
        stream: body
            .get("stream")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false),
        sampling: decode_sampling(&body),
        tools,
        tool_choice,
        custom_tools,
    })
}

/// The refusal for a request that leans on server-side state.
fn stateless(field: &str) -> GatewayError {
    bad_request(format!(
        "{field} is not supported: this gateway keeps no responses, so send the whole conversation in input"
    ))
}

/// Decode one input item onto `into`.
///
/// Consecutive tool calls fold into one assistant turn, joined to the assistant
/// message just before them, which is how a chat-completions conversation (and
/// so every chat template) represents a turn that spoke and then called.
fn decode_item(value: &JsonValue, into: &mut Vec<ChatMessage>) -> Result<(), GatewayError> {
    let fields = value
        .as_object()
        .ok_or_else(|| bad_request("each input item must be an object"))?;
    let kind = fields.get("type").and_then(JsonValue::as_str);
    match kind {
        // An item without a type is the "easy" message form: a role and content.
        Some("message") | None => decode_message(fields, into),
        Some("function_call") => {
            let call = decode_call(fields, function_arguments)?;
            push_call(into, call);
            Ok(())
        }
        Some("custom_tool_call") => {
            let call = decode_call(fields, custom_arguments)?;
            push_call(into, call);
            Ok(())
        }
        Some("function_call_output") | Some("custom_tool_call_output") => {
            let call_id = fields
                .get("call_id")
                .and_then(JsonValue::as_str)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| bad_request("a tool output item needs its call_id"))?;
            let mut message = tool_output(fields.get("output"))?;
            message.tool_call_id = Some(call_id.to_owned());
            into.push(message);
            Ok(())
        }
        Some("item_reference") => Err(stateless("item_reference")),
        // Reasoning comes back encrypted for a hosted model to resume; no local
        // runtime can read it. Calls to hosted tools (web search, file search,
        // a hosted shell) are history of tools this gateway never offers.
        Some(_) => Ok(()),
    }
}

/// Decode a `message` item, pushing it unless it carried nothing.
fn decode_message(
    fields: &BTreeMap<String, JsonValue>,
    into: &mut Vec<ChatMessage>,
) -> Result<(), GatewayError> {
    let role = match fields.get("role").and_then(JsonValue::as_str) {
        Some("user") => ChatRole::User,
        Some("assistant") => ChatRole::Assistant,
        Some("system") | Some("developer") => ChatRole::System,
        Some(other) => return Err(bad_request(format!("unsupported message role {other}"))),
        None => return Err(bad_request("each message item needs a role")),
    };
    let message = match fields.get("content") {
        Some(JsonValue::String(text)) => ChatMessage::new(role, text.clone()),
        Some(JsonValue::Array(parts)) => decode_parts(role, parts)?,
        _ => return Err(bad_request("message content must be a string or an array")),
    };
    if !message.content.is_empty() || !message.attachments.is_empty() {
        into.push(message);
    }
    Ok(())
}

/// A message's content parts as one kernel message: text joined, images
/// attached, and anything else named in a placeholder so the turn keeps saying
/// what was there.
fn decode_parts(role: ChatRole, parts: &[JsonValue]) -> Result<ChatMessage, GatewayError> {
    let mut text = String::new();
    let mut attachments = Vec::new();
    let mut dropped: Vec<&str> = Vec::new();
    for part in parts.iter().filter_map(JsonValue::as_object) {
        match part.get("type").and_then(JsonValue::as_str) {
            Some("input_text") | Some("output_text") | Some("text") => {
                if let Some(chunk) = part.get("text").and_then(JsonValue::as_str) {
                    text.push_str(chunk);
                }
            }
            Some("refusal") => {
                if let Some(chunk) = part.get("refusal").and_then(JsonValue::as_str) {
                    text.push_str(chunk);
                }
            }
            Some("input_image") => {
                let url = part
                    .get("image_url")
                    .and_then(JsonValue::as_str)
                    .ok_or_else(|| bad_request("an input_image needs an image_url data: URI"))?;
                attachments.push(decode_image_data_uri(url)?);
            }
            Some(other) => dropped.push(other),
            None => {}
        }
    }
    if text.is_empty() && attachments.is_empty() && !dropped.is_empty() {
        dropped.dedup();
        text = format!("[unsupported content: {}]", dropped.join(", "));
    }
    let mut message = ChatMessage::new(role, text);
    message.attachments = attachments;
    Ok(message)
}

/// A replayed tool call, its arguments read by `arguments`.
fn decode_call(
    fields: &BTreeMap<String, JsonValue>,
    arguments: fn(&BTreeMap<String, JsonValue>) -> JsonValue,
) -> Result<ToolCall, GatewayError> {
    let call_id = fields
        .get("call_id")
        .and_then(JsonValue::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| bad_request("a tool call item needs its call_id"))?;
    let name = fields
        .get("name")
        .and_then(JsonValue::as_str)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| bad_request("a tool call item needs its name"))?;
    Ok(ToolCall::with_id(call_id, name, arguments(fields)))
}

/// A `function_call`'s JSON-encoded arguments as an object. A model can emit
/// arguments that do not parse, and the client replays them as they were, so
/// those are kept as text under one key rather than refusing the turn.
fn function_arguments(fields: &BTreeMap<String, JsonValue>) -> JsonValue {
    match fields.get("arguments") {
        Some(JsonValue::String(encoded)) => match serde_json::from_str::<JsonValue>(encoded) {
            Ok(value @ JsonValue::Object(_)) => value,
            _ => single_argument("arguments", encoded),
        },
        Some(object @ JsonValue::Object(_)) => object.clone(),
        _ => JsonValue::Object(BTreeMap::new()),
    }
}

/// A `custom_tool_call`'s raw input, as the one argument the model was offered.
fn custom_arguments(fields: &BTreeMap<String, JsonValue>) -> JsonValue {
    let input = fields
        .get("input")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    single_argument(CUSTOM_INPUT, input)
}

fn single_argument(key: &str, value: &str) -> JsonValue {
    JsonValue::Object(BTreeMap::from([(
        key.to_owned(),
        JsonValue::String(value.to_owned()),
    )]))
}

/// Append `call` to the assistant turn it belongs to: the last message, when
/// that is an assistant turn, or a new empty one.
fn push_call(into: &mut Vec<ChatMessage>, call: ToolCall) {
    if let Some(last) = into.last_mut()
        && last.role == ChatRole::Assistant
    {
        last.tool_calls.push(call);
        return;
    }
    let mut message = ChatMessage::new(ChatRole::Assistant, "");
    message.tool_calls.push(call);
    into.push(message);
}

/// A tool output as a tool message: a string as is, or its content parts as
/// text with images attached, the way a message's parts read. Codex's
/// `view_image` answers with an image this way.
fn tool_output(value: Option<&JsonValue>) -> Result<ChatMessage, GatewayError> {
    let Some(JsonValue::Array(parts)) = value else {
        let text = value.and_then(JsonValue::as_str).unwrap_or_default();
        return Ok(ChatMessage::new(ChatRole::Tool, text));
    };
    let mut texts = Vec::new();
    let mut attachments = Vec::new();
    for part in parts.iter().filter_map(JsonValue::as_object) {
        match part.get("type").and_then(JsonValue::as_str) {
            Some("input_text") | Some("output_text") | Some("text") => {
                if let Some(text) = part.get("text").and_then(JsonValue::as_str) {
                    texts.push(text.to_owned());
                }
            }
            Some("input_image") => {
                let url = part
                    .get("image_url")
                    .and_then(JsonValue::as_str)
                    .ok_or_else(|| bad_request("an input_image needs an image_url data: URI"))?;
                attachments.push(decode_image_data_uri(url)?);
            }
            Some(other) => texts.push(format!("[unsupported content: {other}]")),
            None => {}
        }
    }
    let mut message = ChatMessage::new(ChatRole::Tool, texts.join("\n"));
    message.attachments = attachments;
    Ok(message)
}

/// The tools a local model can be offered, and which of them are `custom`.
///
/// `function` tools carry over as they are. A `custom` (freeform) tool becomes
/// a function taking one string. Everything else is dropped rather than
/// refused, so a turn still runs: hosted tools (`web_search`, `file_search`, a
/// hosted shell) need a service behind them, and a `namespace` groups tools
/// whose calls a client expects back in a form only a hosted model produces.
fn decode_tools(value: Option<&JsonValue>) -> (Vec<ToolSpec>, BTreeSet<String>) {
    let mut tools = Vec::new();
    let mut custom = BTreeSet::new();
    let Some(JsonValue::Array(entries)) = value else {
        return (tools, custom);
    };
    for fields in entries.iter().filter_map(JsonValue::as_object) {
        let Some(name) = fields
            .get("name")
            .and_then(JsonValue::as_str)
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        let description = fields
            .get("description")
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        match fields.get("type").and_then(JsonValue::as_str) {
            Some("function") => tools.push(ToolSpec::new(
                name,
                description,
                fields
                    .get("parameters")
                    .cloned()
                    .unwrap_or_else(|| JsonValue::Object(BTreeMap::new())),
            )),
            Some("custom") => {
                tools.push(ToolSpec::new(name, description, custom_parameters()));
                custom.insert(name.to_owned());
            }
            _ => {}
        }
    }
    (tools, custom)
}

/// The parameters a `custom` tool is offered with: one required string.
fn custom_parameters() -> JsonValue {
    let string = |description: &str| {
        JsonValue::Object(BTreeMap::from([
            ("type".to_owned(), JsonValue::String("string".to_owned())),
            (
                "description".to_owned(),
                JsonValue::String(description.to_owned()),
            ),
        ]))
    };
    JsonValue::Object(BTreeMap::from([
        ("type".to_owned(), JsonValue::String("object".to_owned())),
        (
            "properties".to_owned(),
            JsonValue::Object(BTreeMap::from([(
                CUSTOM_INPUT.to_owned(),
                string("The tool's whole input, as raw text."),
            )])),
        ),
        (
            "required".to_owned(),
            JsonValue::Array(vec![JsonValue::String(CUSTOM_INPUT.to_owned())]),
        ),
    ]))
}

/// Translate `tool_choice` to the kernel's chat-completions form: `none`
/// clears `tools`, `required` passes through, a forced tool becomes the
/// function form, and `allowed_tools` narrows `tools` to the ones it names
/// (with its own `auto` or `required` mode). `auto` and anything unrecognized
/// are the default.
fn decode_tool_choice(value: Option<&JsonValue>, tools: &mut Vec<ToolSpec>) -> Option<JsonValue> {
    match value? {
        JsonValue::String(choice) => match choice.as_str() {
            "none" => {
                tools.clear();
                None
            }
            "required" => Some(JsonValue::String("required".to_owned())),
            _ => None,
        },
        JsonValue::Object(fields) => {
            let kind = fields.get("type").and_then(JsonValue::as_str)?;
            if kind == "allowed_tools" {
                let allowed: BTreeSet<&str> = fields
                    .get("tools")
                    .and_then(JsonValue::as_array)
                    .map(|entries| {
                        entries
                            .iter()
                            .filter_map(|entry| entry.as_object()?.get("name")?.as_str())
                            .collect()
                    })
                    .unwrap_or_default();
                tools.retain(|tool| allowed.contains(tool.name.as_str()));
                let required = fields.get("mode").and_then(JsonValue::as_str) == Some("required");
                return (required && !tools.is_empty())
                    .then(|| JsonValue::String("required".to_owned()));
            }
            if kind != "function" && kind != "custom" {
                return None;
            }
            let name = fields.get("name").and_then(JsonValue::as_str)?;
            let function =
                BTreeMap::from([("name".to_owned(), JsonValue::String(name.to_owned()))]);
            Some(JsonValue::Object(BTreeMap::from([
                ("type".to_owned(), JsonValue::String("function".to_owned())),
                ("function".to_owned(), JsonValue::Object(function)),
            ])))
        }
        _ => None,
    }
}

/// The sampling parameters this surface honors, under the kernel's names.
///
/// Only these reach the runtime's parameter guard; the keys accepted and
/// ignored above never do. A wrong-typed value is ignored, per the module's
/// lenient posture.
fn decode_sampling(body: &BTreeMap<String, JsonValue>) -> BTreeMap<String, JsonValue> {
    let mut sampling = BTreeMap::new();
    if let Ok(Some(value)) = param_decoding::int_param(body, "max_output_tokens") {
        sampling.insert("max_tokens".to_owned(), JsonValue::Int(value));
    }
    for key in ["temperature", "top_p"] {
        if let Ok(Some(value)) = param_decoding::number_param(body, key) {
            sampling.insert(key.to_owned(), JsonValue::Double(value));
        }
    }
    if let Some(format) = response_format(body.get("text")) {
        sampling.insert("response_format".to_owned(), format);
    }
    sampling
}

/// `text.format` as the chat surface's `response_format`, for a structured
/// one. Plain text is the default and maps to nothing.
fn response_format(text: Option<&JsonValue>) -> Option<JsonValue> {
    let format = text?.as_object()?.get("format")?.as_object()?;
    match format.get("type").and_then(JsonValue::as_str)? {
        "json_object" => Some(JsonValue::Object(BTreeMap::from([(
            "type".to_owned(),
            JsonValue::String("json_object".to_owned()),
        )]))),
        "json_schema" => {
            let schema: BTreeMap<String, JsonValue> = format
                .iter()
                .filter(|(key, _)| key.as_str() != "type")
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            Some(JsonValue::Object(BTreeMap::from([
                (
                    "type".to_owned(),
                    JsonValue::String("json_schema".to_owned()),
                ),
                ("json_schema".to_owned(), JsonValue::Object(schema)),
            ])))
        }
        _ => None,
    }
}

/// The kernel chat payload for a decoded request.
pub fn responses_payload(request: &ResponsesRequest) -> JsonValue {
    let mut payload = BTreeMap::new();
    payload.insert(
        "messages".to_owned(),
        JsonValue::Array(
            request
                .messages
                .iter()
                .map(ChatMessage::payload_value)
                .collect(),
        ),
    );
    if !request.tools.is_empty() {
        payload.insert(
            "tools".to_owned(),
            JsonValue::Array(request.tools.iter().map(ToolSpec::payload_value).collect()),
        );
        if let Some(tool_choice) = &request.tool_choice {
            payload.insert("tool_choice".to_owned(), tool_choice.clone());
        }
    }
    for (key, value) in &request.sampling {
        payload.insert(key.clone(), value.clone());
    }
    JsonValue::Object(payload)
}

#[cfg(test)]
mod tests;
