//! The Responses handler end to end against a mock port: the SSE event grammar
//! Codex reads, tool calls out and back, the in-band failure and timeout, the
//! unary shape, and the requests Codex actually sends.

mod common;

use std::sync::Mutex;

use common::MockPort;
use gateway::error::GatewayErrorKind;
use gateway::handlers::GatewayHandling;
use gateway::handlers::responses::OpenAIResponsesHandler;
use gateway::identity::GatewayIdentity;
use gateway::request::GatewayRequest;
use gateway::responder::{GatewayResponder, ResponsePart};
use gateway::router::standard_routes;
use gateway::scopes::GatewayScopes;
use kernel::capabilities::{CapabilityChunk, GenerationStats, ToolCall};
use kernel::records::{Capability, JsonValue};
use runtime::adapters::RuntimeError;
use serde_json::Value;

const CODEX_FIRST_TURN: &str = include_str!("fixtures/responses/codex-first-turn.json");
const CODEX_AFTER_TOOL_CALL: &str = include_str!("fixtures/responses/codex-after-tool-call.json");

fn identity() -> GatewayIdentity {
    GatewayIdentity::new("client", "Client", GatewayScopes::all())
}

fn request(body: &str) -> GatewayRequest {
    GatewayRequest::new(
        "POST",
        "/v1/responses",
        Vec::new(),
        body.as_bytes().to_vec(),
    )
}

fn collect(mut rx: tokio::sync::mpsc::UnboundedReceiver<ResponsePart>) -> (Option<u16>, String) {
    let mut status = None;
    let mut body = Vec::new();
    while let Ok(part) = rx.try_recv() {
        match part {
            ResponsePart::Head { status: code, .. } => status = Some(code),
            ResponsePart::Chunk(bytes) => body.extend(bytes),
        }
    }
    (status, String::from_utf8_lossy(&body).into_owned())
}

/// Each event's name and payload, in order.
fn events(out: &str) -> Vec<(String, Value)> {
    out.split("\n\n")
        .filter(|frame| !frame.trim().is_empty())
        .map(|frame| {
            let event = frame
                .lines()
                .find_map(|line| line.strip_prefix("event: "))
                .expect("event line")
                .to_owned();
            let data = frame
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .expect("data line");
            (event, serde_json::from_str(data).expect("json payload"))
        })
        .collect()
}

fn names(events: &[(String, Value)]) -> Vec<&str> {
    events.iter().map(|(name, _)| name.as_str()).collect()
}

/// A port with one tool-capable model named `qwen3`, which is what the Codex
/// fixtures ask for.
fn tool_port(chunks: Vec<CapabilityChunk>) -> MockPort {
    let (mut port, _id) = MockPort::with_ready_model("qwen3");
    port.shelf[0].capabilities.push(Capability::tools());
    port.chunks = chunks;
    port
}

async fn run(port: &MockPort, body: &str) -> (Option<u16>, String) {
    let (responder, rx) = GatewayResponder::new();
    let _ = OpenAIResponsesHandler::default()
        .handle(&request(body), &identity(), port, &responder)
        .await;
    collect(rx)
}

#[tokio::test]
async fn a_codex_turn_streams_text_and_completes() {
    let port = tool_port(vec![
        CapabilityChunk::Text("Hello".to_owned()),
        CapabilityChunk::Text(" there".to_owned()),
        CapabilityChunk::Done(Some(GenerationStats {
            prompt_tokens: Some(40),
            completion_tokens: Some(2),
            ..Default::default()
        })),
    ]);
    let (status, out) = run(&port, CODEX_FIRST_TURN).await;
    assert_eq!(status, Some(200));
    let events = events(&out);
    assert_eq!(names(&events).first(), Some(&"response.created"));
    assert_eq!(names(&events).last(), Some(&"response.completed"));
    let completed = &events.last().expect("terminal").1["response"];
    assert_eq!(completed["output"][0]["content"][0]["text"], "Hello there");
    assert_eq!(completed["model"], "qwen3");
    assert_eq!(completed["usage"]["input_tokens"], 40);
    assert!(!out.contains("[DONE]"));

    // What reached the runtime: Codex's developer prompt as system turns, its
    // functions as tools, and none of the hosted-service fields.
    let invoked = port.invoked.lock().expect("invoked");
    let (_, payload, _) = invoked.last().expect("invoked once");
    let payload = payload.as_object().expect("object");
    let tools = payload
        .get("tools")
        .and_then(JsonValue::as_array)
        .expect("tools");
    assert_eq!(tools.len(), 7);
    for key in [
        "store",
        "include",
        "prompt_cache_key",
        "reasoning",
        "client_metadata",
    ] {
        assert!(!payload.contains_key(key), "{key} leaked into the payload");
    }
}

#[tokio::test]
async fn a_tool_call_goes_out_as_a_function_call_item_with_its_call_id() {
    let mut arguments = std::collections::BTreeMap::new();
    arguments.insert("cmd".to_owned(), JsonValue::String("ls".to_owned()));
    let port = tool_port(vec![
        CapabilityChunk::ToolCall(ToolCall::with_id(
            "call_7",
            "exec_command",
            JsonValue::Object(arguments),
        )),
        CapabilityChunk::Done(None),
    ]);
    let (_, out) = run(&port, CODEX_FIRST_TURN).await;
    let events = events(&out);
    let done = events
        .iter()
        .find(|(name, _)| name == "response.output_item.done")
        .expect("an item");
    assert_eq!(done.1["item"]["type"], "function_call");
    assert_eq!(done.1["item"]["call_id"], "call_7");
    assert_eq!(done.1["item"]["arguments"], r#"{"cmd":"ls"}"#);
    assert_eq!(names(&events).last(), Some(&"response.completed"));
}

#[tokio::test]
async fn the_request_after_a_tool_call_reaches_the_runtime_as_a_call_and_its_answer() {
    let port = tool_port(vec![
        CapabilityChunk::Text("It says: the note".to_owned()),
        CapabilityChunk::Done(None),
    ]);
    let (status, _) = run(&port, CODEX_AFTER_TOOL_CALL).await;
    assert_eq!(status, Some(200));
    let invoked = port.invoked.lock().expect("invoked");
    let (_, payload, _) = invoked.last().expect("invoked once");
    let messages = payload
        .as_object()
        .and_then(|fields| fields.get("messages"))
        .and_then(JsonValue::as_array)
        .expect("messages");
    let roles: Vec<&str> = messages
        .iter()
        .filter_map(|message| message.as_object()?.get("role")?.as_str())
        .collect();
    assert_eq!(
        roles,
        vec!["system", "system", "user", "user", "assistant", "tool"]
    );
}

#[tokio::test]
async fn a_runtime_failure_mid_stream_ends_in_response_failed() {
    let mut port = tool_port(vec![CapabilityChunk::Text("partial".to_owned())]);
    port.stream_error = Some(RuntimeError::Rejected("options do not fit".to_owned()));
    let (responder, rx) = GatewayResponder::new();
    let result = OpenAIResponsesHandler::default()
        .handle(&request(CODEX_FIRST_TURN), &identity(), &port, &responder)
        .await;
    assert_eq!(
        result.expect_err("the run failed").kind,
        GatewayErrorKind::BadRequest
    );
    let (status, out) = collect(rx);
    assert_eq!(status, Some(200));
    let events = events(&out);
    let (name, terminal) = events.last().expect("terminal");
    assert_eq!(name, "response.failed");
    // A request the runtime refused is final, so the client does not retry it.
    assert_eq!(terminal["response"]["error"]["code"], "invalid_prompt");
    assert_eq!(
        terminal["response"]["error"]["message"],
        "options do not fit"
    );
    assert_eq!(
        terminal["response"]["output"][0]["content"][0]["text"],
        "partial"
    );
    assert!(!out.contains("[DONE]"));
}

#[tokio::test]
async fn a_run_past_its_deadline_ends_in_response_failed_with_timeout() {
    let mut port = tool_port(vec![CapabilityChunk::Text("slow".to_owned())]);
    port.open_streams = Some(Mutex::new(Vec::new()));
    let (responder, rx) = GatewayResponder::new();
    let handler = OpenAIResponsesHandler {
        run_timeout_seconds: 0,
    };
    handler
        .handle(&request(CODEX_FIRST_TURN), &identity(), &port, &responder)
        .await
        .expect("a timeout is reported in band");
    let (_, out) = collect(rx);
    let events = events(&out);
    let (name, terminal) = events.last().expect("terminal");
    assert_eq!(name, "response.failed");
    assert_eq!(terminal["response"]["error"]["code"], "timeout");
    assert_eq!(terminal["response"]["output"][0]["type"], "message");
}

#[tokio::test]
async fn a_unary_request_gets_one_response_object() {
    let port = tool_port(vec![
        CapabilityChunk::Text("Hi".to_owned()),
        CapabilityChunk::Done(Some(GenerationStats {
            prompt_tokens: Some(3),
            completion_tokens: Some(1),
            ..Default::default()
        })),
    ]);
    let (status, out) = run(&port, r#"{"model":"qwen3","input":"hello"}"#).await;
    assert_eq!(status, Some(200));
    let value: Value = serde_json::from_str(&out).expect("one json body");
    assert_eq!(value["object"], "response");
    assert_eq!(value["status"], "completed");
    assert!(
        value["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("resp_"))
    );
    assert_eq!(value["output"][0]["content"][0]["text"], "Hi");
    assert_eq!(value["usage"]["total_tokens"], 4);
}

#[tokio::test]
async fn a_unary_reply_keeps_reasoning_and_the_order_items_came_in() {
    let chunks = vec![
        CapabilityChunk::Text("A".to_owned()),
        CapabilityChunk::ToolCall(ToolCall::with_id(
            "call_f",
            "f",
            JsonValue::Object(Default::default()),
        )),
        CapabilityChunk::Thinking("R".to_owned()),
        CapabilityChunk::Text("B".to_owned()),
        CapabilityChunk::Done(None),
    ];
    let unary_port = tool_port(chunks.clone());
    let (_, unary) = run(&unary_port, r#"{"model":"qwen3","input":"go"}"#).await;
    let unary: Value = serde_json::from_str(&unary).expect("one json body");

    let streamed_port = tool_port(chunks);
    let (_, streamed) = run(
        &streamed_port,
        r#"{"model":"qwen3","input":"go","stream":true}"#,
    )
    .await;
    let events = events(&streamed);
    let completed = &events.last().expect("terminal").1["response"];

    let kinds = |output: &Value| -> Vec<String> {
        output
            .as_array()
            .expect("output")
            .iter()
            .map(|item| item["type"].as_str().expect("type").to_owned())
            .collect()
    };
    assert_eq!(
        kinds(&unary["output"]),
        vec!["message", "function_call", "reasoning", "message"]
    );
    assert_eq!(kinds(&unary["output"]), kinds(&completed["output"]));
    assert_eq!(unary["output"][2]["content"][0]["text"], "R");
    assert_eq!(unary["output"][3]["content"][0]["text"], "B");
}

#[tokio::test]
async fn tools_on_a_model_without_tool_support_are_refused_before_streaming() {
    let (mut port, _id) = MockPort::with_ready_model("qwen3");
    port.chunks = vec![CapabilityChunk::Done(None)];
    let (responder, rx) = GatewayResponder::new();
    let error = OpenAIResponsesHandler::default()
        .handle(&request(CODEX_FIRST_TURN), &identity(), &port, &responder)
        .await
        .expect_err("no tool support");
    assert_eq!(error.kind, GatewayErrorKind::BadRequest);
    assert!(error.message.contains("does not support tool calling"));
    assert_eq!(collect(rx).0, None);
}

#[tokio::test]
async fn a_stateful_request_is_refused_before_anything_runs() {
    let port = tool_port(vec![CapabilityChunk::Done(None)]);
    let (responder, _rx) = GatewayResponder::new();
    let error = OpenAIResponsesHandler::default()
        .handle(
            &request(r#"{"model":"qwen3","input":"hi","previous_response_id":"resp_1"}"#),
            &identity(),
            &port,
            &responder,
        )
        .await
        .expect_err("stateful");
    assert_eq!(error.kind, GatewayErrorKind::BadRequest);
    assert!(port.invoked.lock().expect("invoked").is_empty());
}

#[test]
fn the_route_is_registered_as_routed_inference() {
    let route = standard_routes()
        .into_iter()
        .find(|route| route.path == "/v1/responses")
        .expect("/v1/responses is served");
    assert_eq!(route.method, "POST");
    assert!(route.inference);
    assert!(route.routed);
}
