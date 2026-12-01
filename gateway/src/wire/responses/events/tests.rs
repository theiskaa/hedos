use std::collections::BTreeSet;

use kernel::capabilities::{GenerationStats, ToolCall};
use kernel::records::JsonValue;
use serde_json::Value;

use super::*;

fn stream(custom: &[&str]) -> ResponseStream {
    let custom: BTreeSet<String> = custom.iter().map(|name| (*name).to_owned()).collect();
    ResponseStream::new("resp_abc", "qwen3", 1_700_000_000, custom)
}

/// Each frame's `event:` name and payload, checking the two name the same
/// type.
fn frames(bytes: &[u8]) -> Vec<(String, Value)> {
    let text = String::from_utf8(bytes.to_vec()).expect("utf8");
    text.split("\n\n")
        .filter(|frame| !frame.is_empty())
        .map(|frame| {
            let mut lines = frame.lines();
            let event = lines
                .next()
                .and_then(|line| line.strip_prefix("event: "))
                .expect("event line")
                .to_owned();
            let data = lines
                .next()
                .and_then(|line| line.strip_prefix("data: "))
                .expect("data line");
            let value: Value = serde_json::from_str(data).expect("json payload");
            assert_eq!(value["type"], event.as_str());
            (event, value)
        })
        .collect()
}

fn names(frames: &[(String, Value)]) -> Vec<&str> {
    frames.iter().map(|(event, _)| event.as_str()).collect()
}

fn call(id: &str, name: &str, arguments: JsonValue) -> ToolCall {
    ToolCall::with_id(id, name, arguments)
}

fn object(pairs: &[(&str, JsonValue)]) -> JsonValue {
    JsonValue::Object(
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect(),
    )
}

#[test]
fn a_text_reply_opens_streams_and_closes_one_message_then_completes() {
    let mut reply = stream(&[]);
    let mut bytes = reply.start();
    bytes.extend(reply.text("Hel"));
    bytes.extend(reply.text("lo"));
    bytes.extend(reply.finish(Some(&GenerationStats {
        prompt_tokens: Some(7),
        completion_tokens: Some(2),
        ..Default::default()
    })));
    let frames = frames(&bytes);
    assert_eq!(
        names(&frames),
        vec![
            "response.created",
            "response.in_progress",
            "response.output_item.added",
            "response.content_part.added",
            "response.output_text.delta",
            "response.output_text.delta",
            "response.output_text.done",
            "response.content_part.done",
            "response.output_item.done",
            "response.completed",
        ]
    );
    let sequence: Vec<u64> = frames
        .iter()
        .map(|(_, value)| value["sequence_number"].as_u64().expect("sequence"))
        .collect();
    assert_eq!(sequence, (0..frames.len() as u64).collect::<Vec<_>>());

    let item_id = frames[2].1["item"]["id"]
        .as_str()
        .expect("item id")
        .to_owned();
    for (_, value) in &frames[3..9] {
        assert_eq!(value["output_index"], 0);
    }
    assert_eq!(frames[4].1["item_id"], item_id.as_str());
    assert_eq!(frames[6].1["text"], "Hello");

    let completed = &frames[9].1["response"];
    assert_eq!(completed["id"], "resp_abc");
    assert_eq!(completed["status"], "completed");
    assert_eq!(completed["output"][0]["content"][0]["text"], "Hello");
    assert_eq!(completed["usage"]["input_tokens"], 7);
    assert_eq!(completed["usage"]["output_tokens"], 2);
    assert_eq!(completed["usage"]["total_tokens"], 9);
    // The opening events carry no usage yet.
    assert!(frames[0].1["response"].get("usage").is_none());
}

#[test]
fn reasoning_then_text_then_a_call_are_three_items_in_order() {
    let mut reply = stream(&[]);
    let mut bytes = reply.reasoning("think");
    bytes.extend(reply.text("ok"));
    let arguments = object(&[("cmd", JsonValue::String("ls".to_owned()))]);
    bytes.extend(reply.tool_call(&call("call_9", "exec_command", arguments)));
    bytes.extend(reply.finish(None));
    let frames = frames(&bytes);
    assert_eq!(
        names(&frames),
        vec![
            "response.output_item.added",
            "response.reasoning_text.delta",
            "response.reasoning_text.done",
            "response.output_item.done",
            "response.output_item.added",
            "response.content_part.added",
            "response.output_text.delta",
            "response.output_text.done",
            "response.content_part.done",
            "response.output_item.done",
            "response.output_item.added",
            "response.function_call_arguments.delta",
            "response.function_call_arguments.done",
            "response.output_item.done",
            "response.completed",
        ]
    );
    let output = &frames[14].1["response"]["output"];
    assert_eq!(output[0]["type"], "reasoning");
    assert_eq!(output[0]["content"][0]["text"], "think");
    assert_eq!(output[1]["type"], "message");
    assert_eq!(output[2]["type"], "function_call");
    assert_eq!(output[2]["call_id"], "call_9");
    assert_eq!(output[2]["name"], "exec_command");
    assert_eq!(output[2]["arguments"], r#"{"cmd":"ls"}"#);
    assert_eq!(frames[13].1["output_index"], 2);
    let ids: BTreeSet<&str> = output
        .as_array()
        .expect("output")
        .iter()
        .map(|item| item["id"].as_str().expect("id"))
        .collect();
    assert_eq!(ids.len(), 3);
}

#[test]
fn a_custom_tool_call_goes_out_with_its_raw_input() {
    let mut reply = stream(&["apply_patch"]);
    let arguments = object(&[(
        CUSTOM_INPUT,
        JsonValue::String("*** Begin Patch\n".to_owned()),
    )]);
    let bytes = reply.tool_call(&call("c1", "apply_patch", arguments));
    let frames = frames(&bytes);
    assert_eq!(
        names(&frames),
        vec![
            "response.output_item.added",
            "response.custom_tool_call_input.delta",
            "response.custom_tool_call_input.done",
            "response.output_item.done",
        ]
    );
    let item = &frames[3].1["item"];
    assert_eq!(item["type"], "custom_tool_call");
    assert_eq!(item["input"], "*** Begin Patch\n");
    assert_eq!(item["call_id"], "c1");
}

#[test]
fn a_custom_call_answered_in_another_shape_keeps_everything_the_model_said() {
    let mut reply = stream(&["apply_patch"]);
    let arguments = object(&[("patch", JsonValue::String("x".to_owned()))]);
    let bytes = reply.tool_call(&call("c1", "apply_patch", arguments));
    let frames = frames(&bytes);
    assert_eq!(frames[3].1["item"]["input"], r#"{"patch":"x"}"#);
}

#[test]
fn running_out_of_tokens_is_incomplete_unless_a_tool_was_called() {
    let length = GenerationStats {
        finish_reason: Some("length".to_owned()),
        ..Default::default()
    };
    let mut cut = stream(&[]);
    cut.text("partial");
    let frames_cut = frames(&cut.finish(Some(&length)));
    let (event, value) = frames_cut.last().expect("terminal");
    assert_eq!(event, "response.incomplete");
    assert_eq!(value["response"]["status"], "incomplete");
    assert_eq!(
        value["response"]["incomplete_details"]["reason"],
        "max_output_tokens"
    );

    let mut called = stream(&[]);
    called.tool_call(&call("a", "f", object(&[])));
    let frames_called = frames(&called.finish(Some(&length)));
    assert_eq!(
        frames_called.last().expect("terminal").0,
        "response.completed"
    );
}

#[test]
fn a_failure_closes_the_open_item_and_ends_in_response_failed() {
    let mut reply = stream(&[]);
    reply.start();
    reply.text("half");
    let frames = frames(&reply.failed("invalid_prompt", "no"));
    assert_eq!(
        names(&frames),
        vec![
            "response.output_text.done",
            "response.content_part.done",
            "response.output_item.done",
            "response.failed",
        ]
    );
    let response = &frames[3].1["response"];
    assert_eq!(response["status"], "failed");
    assert_eq!(response["error"]["code"], "invalid_prompt");
    assert_eq!(response["error"]["message"], "no");
    assert_eq!(response["output"][0]["content"][0]["text"], "half");
}

#[test]
fn the_unary_response_is_the_same_object_the_stream_completes_with() {
    let mut streamed = stream(&[]);
    streamed.text("hi");
    streamed.tool_call(&call("a", "f", object(&[])));
    let mut whole = stream(&[]);
    whole.text("hi");
    whole.tool_call(&call("a", "f", object(&[])));
    let terminal = frames(&streamed.finish(None)).pop().expect("terminal").1;
    assert_eq!(whole.into_response(None), terminal["response"]);
}
