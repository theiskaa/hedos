use std::collections::BTreeMap;

use kernel::capabilities::ChatRole;
use kernel::records::JsonValue;

use super::*;

/// A request body Codex 0.171 sent, captured against a stub server.
const CODEX_FIRST_TURN: &str =
    include_str!("../../../tests/fixtures/responses/codex-first-turn.json");
/// The request Codex sent after its `exec_command` call ran.
const CODEX_AFTER_TOOL_CALL: &str =
    include_str!("../../../tests/fixtures/responses/codex-after-tool-call.json");

fn body(json: &str) -> BTreeMap<String, JsonValue> {
    match serde_json::from_str::<JsonValue>(json).expect("valid json") {
        JsonValue::Object(fields) => fields,
        other => panic!("not an object: {other:?}"),
    }
}

fn decode(json: &str) -> Result<ResponsesRequest, GatewayError> {
    decode_responses_request(body(json))
}

#[test]
fn a_codex_first_turn_decodes_with_its_developer_prompt_as_system() {
    let request = decode(CODEX_FIRST_TURN).expect("decodes");
    assert_eq!(request.model, "qwen3");
    assert!(request.stream);
    let roles: Vec<ChatRole> = request.messages.iter().map(|m| m.role).collect();
    assert_eq!(
        roles,
        vec![
            ChatRole::System,
            ChatRole::System,
            ChatRole::User,
            ChatRole::User
        ]
    );
    assert_eq!(request.messages[3].content, "read note.txt");
    // Only the sampling keys the runtime guard checks: Codex's store, include,
    // prompt_cache_key, reasoning, and client_metadata never reach it.
    assert!(request.sampling.is_empty());
}

#[test]
fn a_codex_request_offers_its_functions_and_drops_namespaced_and_hosted_tools() {
    let request = decode(CODEX_FIRST_TURN).expect("decodes");
    let names: Vec<&str> = request
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert_eq!(
        names,
        vec![
            "exec_command",
            "write_stdin",
            "request_user_input",
            "view_image",
            "get_goal",
            "create_goal",
            "update_goal"
        ]
    );
    assert!(request.custom_tools.is_empty());
    // `auto` is the default and translates to nothing.
    assert_eq!(request.tool_choice, None);
}

#[test]
fn a_tool_round_trip_becomes_an_assistant_call_and_a_tool_answer() {
    let request = decode(CODEX_AFTER_TOOL_CALL).expect("decodes");
    let call_turn = &request.messages[request.messages.len() - 2];
    assert_eq!(call_turn.role, ChatRole::Assistant);
    assert_eq!(call_turn.tool_calls.len(), 1);
    let call = &call_turn.tool_calls[0];
    assert_eq!(call.id, "call_1");
    assert_eq!(call.name, "exec_command");
    assert_eq!(
        call.arguments.as_object().and_then(|args| args.get("cmd")),
        Some(&JsonValue::String("cat note.txt".to_owned()))
    );
    let answer = request.messages.last().expect("tool answer");
    assert_eq!(answer.role, ChatRole::Tool);
    assert_eq!(answer.tool_call_id.as_deref(), Some("call_1"));
    assert!(answer.content.ends_with("Output:\nthe note\n"));
}

#[test]
fn parallel_calls_join_the_assistant_turn_that_preceded_them() {
    let request = decode(
        r#"{"model":"m","input":[
            {"type":"message","role":"user","content":"go"},
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"on it"}]},
            {"type":"function_call","call_id":"a","name":"one","arguments":"{}"},
            {"type":"function_call","call_id":"b","name":"two","arguments":"{\"x\":1}"},
            {"type":"function_call_output","call_id":"a","output":"1"},
            {"type":"function_call_output","call_id":"b","output":[{"type":"input_text","text":"2"}]}
        ]}"#,
    )
    .expect("decodes");
    assert_eq!(request.messages.len(), 4);
    let turn = &request.messages[1];
    assert_eq!(turn.content, "on it");
    let ids: Vec<&str> = turn.tool_calls.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, vec!["a", "b"]);
    assert_eq!(request.messages[3].content, "2");
}

#[test]
fn reasoning_and_hosted_tool_history_are_dropped() {
    let request = decode(
        r#"{"model":"m","input":[
            {"type":"message","role":"user","content":"hi"},
            {"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"opaque"},
            {"type":"web_search_call","id":"ws_1","status":"completed"},
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]}
        ]}"#,
    )
    .expect("decodes");
    let roles: Vec<ChatRole> = request.messages.iter().map(|m| m.role).collect();
    assert_eq!(roles, vec![ChatRole::User, ChatRole::Assistant]);
}

#[test]
fn a_string_input_and_instructions_make_a_system_and_user_turn() {
    let request = decode(r#"{"model":"m","input":"hi","instructions":"be brief"}"#).unwrap();
    assert_eq!(request.messages.len(), 2);
    assert_eq!(request.messages[0].role, ChatRole::System);
    assert_eq!(request.messages[0].content, "be brief");
    assert_eq!(request.messages[1].role, ChatRole::User);
    assert!(!request.stream);
}

#[test]
fn server_side_state_is_refused_rather_than_silently_lost() {
    for body in [
        r#"{"model":"m","input":"hi","previous_response_id":"resp_1"}"#,
        r#"{"model":"m","input":"hi","conversation":"conv_1"}"#,
        r#"{"model":"m","input":[{"type":"item_reference","id":"msg_1"}]}"#,
    ] {
        let error = decode(body).expect_err(body);
        assert_eq!(error.kind, GatewayErrorKind::BadRequest);
        assert!(
            error.message.contains("keeps no responses"),
            "{}",
            error.message
        );
    }
    // An explicit null is the same as absent.
    assert!(decode(r#"{"model":"m","input":"hi","previous_response_id":null}"#).is_ok());
}

#[test]
fn a_missing_model_or_input_is_a_bad_request() {
    assert!(decode(r#"{"input":"hi"}"#).is_err());
    assert!(decode(r#"{"model":"m"}"#).is_err());
    assert!(decode(r#"{"model":"m","input":[]}"#).is_err());
}

#[test]
fn a_custom_tool_is_offered_as_one_string_and_its_replayed_call_reads_back() {
    let request = decode(
        r#"{"model":"m","tools":[{"type":"custom","name":"apply_patch","description":"edit",
            "format":{"type":"grammar","syntax":"lark","definition":"start: x"}}],
        "input":[
            {"type":"message","role":"user","content":"patch"},
            {"type":"custom_tool_call","call_id":"c","name":"apply_patch","input":"*** Begin Patch"},
            {"type":"custom_tool_call_output","call_id":"c","output":"done"}
        ]}"#,
    )
    .expect("decodes");
    assert!(request.custom_tools.contains("apply_patch"));
    let spec = &request.tools[0];
    assert_eq!(spec.name, "apply_patch");
    let required = spec
        .parameters
        .as_object()
        .and_then(|schema| schema.get("required"));
    assert_eq!(
        required,
        Some(&JsonValue::Array(vec![JsonValue::String(
            CUSTOM_INPUT.to_owned()
        )]))
    );
    let call = &request.messages[1].tool_calls[0];
    assert_eq!(
        call.arguments
            .as_object()
            .and_then(|args| args.get(CUSTOM_INPUT)),
        Some(&JsonValue::String("*** Begin Patch".to_owned()))
    );
    assert_eq!(request.messages[2].tool_call_id.as_deref(), Some("c"));
}

#[test]
fn unparseable_replayed_arguments_are_kept_as_text() {
    let request = decode(
        r#"{"model":"m","input":[
            {"type":"function_call","call_id":"a","name":"one","arguments":"{not json"}
        ]}"#,
    )
    .expect("decodes");
    let call = &request.messages[0].tool_calls[0];
    assert_eq!(
        call.arguments
            .as_object()
            .and_then(|args| args.get("arguments")),
        Some(&JsonValue::String("{not json".to_owned()))
    );
}

#[test]
fn tool_choice_translates_to_the_chat_form() {
    let tools = r#""tools":[{"type":"function","name":"f","parameters":{"type":"object"}}]"#;
    let none = decode(&format!(
        r#"{{"model":"m","input":"hi",{tools},"tool_choice":"none"}}"#
    ))
    .unwrap();
    assert!(none.tools.is_empty());
    let required = decode(&format!(
        r#"{{"model":"m","input":"hi",{tools},"tool_choice":"required"}}"#
    ))
    .unwrap();
    assert_eq!(
        required.tool_choice,
        Some(JsonValue::String("required".to_owned()))
    );
    let forced = decode(&format!(
        r#"{{"model":"m","input":"hi",{tools},"tool_choice":{{"type":"function","name":"f"}}}}"#
    ))
    .unwrap();
    let function = forced
        .tool_choice
        .as_ref()
        .and_then(JsonValue::as_object)
        .and_then(|choice| choice.get("function"))
        .and_then(JsonValue::as_object)
        .and_then(|function| function.get("name"));
    assert_eq!(function, Some(&JsonValue::String("f".to_owned())));
}

#[test]
fn sampling_maps_to_the_kernel_names_and_ignores_wrong_types() {
    let request = decode(
        r#"{"model":"m","input":"hi","max_output_tokens":256,"temperature":0.2,"top_p":"x",
            "text":{"format":{"type":"json_schema","name":"out","schema":{"type":"object"}}}}"#,
    )
    .unwrap();
    assert_eq!(
        request.sampling.get("max_tokens"),
        Some(&JsonValue::Int(256))
    );
    assert_eq!(
        request.sampling.get("temperature"),
        Some(&JsonValue::Double(0.2))
    );
    assert!(!request.sampling.contains_key("top_p"));
    assert!(!request.sampling.contains_key("max_output_tokens"));
    let format = request
        .sampling
        .get("response_format")
        .and_then(JsonValue::as_object)
        .expect("response_format");
    assert_eq!(
        format.get("type"),
        Some(&JsonValue::String("json_schema".to_owned()))
    );
    // Plain text is the default and maps to nothing.
    let plain = decode(r#"{"model":"m","input":"hi","text":{"format":{"type":"text"}}}"#).unwrap();
    assert!(plain.sampling.is_empty());
}

#[test]
fn an_image_part_attaches_and_a_remote_one_is_refused() {
    let request = decode(
        r#"{"model":"m","input":[{"type":"message","role":"user","content":[
            {"type":"input_text","text":"what is this"},
            {"type":"input_image","image_url":"data:image/png;base64,aGk="}
        ]}]}"#,
    )
    .unwrap();
    assert_eq!(request.messages[0].attachments.len(), 1);
    let remote = decode(
        r#"{"model":"m","input":[{"type":"message","role":"user","content":[
            {"type":"input_image","image_url":"https://example.com/a.png"}
        ]}]}"#,
    );
    assert!(remote.is_err());
}

#[test]
fn content_this_surface_cannot_carry_leaves_a_placeholder() {
    let request = decode(
        r#"{"model":"m","input":[{"type":"message","role":"user","content":[
            {"type":"input_file","file_id":"f"}
        ]}]}"#,
    )
    .unwrap();
    assert_eq!(
        request.messages[0].content,
        "[unsupported content: input_file]"
    );
}

#[test]
fn the_payload_carries_tools_choice_and_sampling() {
    let request = decode(
        r#"{"model":"m","input":"hi","max_output_tokens":64,"tool_choice":"required",
            "tools":[{"type":"function","name":"f","parameters":{"type":"object"}}]}"#,
    )
    .unwrap();
    let payload = responses_payload(&request);
    let fields = payload.as_object().expect("object");
    assert!(fields.contains_key("messages"));
    assert!(fields.contains_key("tools"));
    assert_eq!(
        fields.get("tool_choice"),
        Some(&JsonValue::String("required".to_owned()))
    );
    assert_eq!(fields.get("max_tokens"), Some(&JsonValue::Int(64)));
}

#[test]
fn an_image_a_tool_answered_with_reaches_the_model() {
    for (call, output) in [
        ("function_call", "function_call_output"),
        ("custom_tool_call", "custom_tool_call_output"),
    ] {
        let request = decode(&format!(
            r#"{{"model":"m","input":[
                {{"type":"{call}","call_id":"v","name":"view_image","arguments":"{{}}","input":""}},
                {{"type":"{output}","call_id":"v","output":[
                    {{"type":"input_text","text":"the screenshot"}},
                    {{"type":"input_image","image_url":"data:image/png;base64,aGk="}}
                ]}}
            ]}}"#
        ))
        .expect("decodes");
        let answer = request.messages.last().expect("tool answer");
        assert_eq!(answer.role, ChatRole::Tool);
        assert_eq!(answer.tool_call_id.as_deref(), Some("v"));
        assert_eq!(answer.content, "the screenshot");
        assert_eq!(answer.attachments.len(), 1, "{output}");
    }
}

#[test]
fn allowed_tools_narrows_what_the_model_is_offered() {
    let tools = r#""tools":[
        {"type":"function","name":"read","parameters":{"type":"object"}},
        {"type":"function","name":"write","parameters":{"type":"object"}}]"#;
    let auto = decode(&format!(
        r#"{{"model":"m","input":"hi",{tools},"tool_choice":
            {{"type":"allowed_tools","mode":"auto","tools":[{{"type":"function","name":"read"}}]}}}}"#
    ))
    .unwrap();
    let names: Vec<&str> = auto.tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(names, vec!["read"]);
    assert_eq!(auto.tool_choice, None);
    let required = decode(&format!(
        r#"{{"model":"m","input":"hi",{tools},"tool_choice":
            {{"type":"allowed_tools","mode":"required","tools":[{{"type":"function","name":"write"}}]}}}}"#
    ))
    .unwrap();
    assert_eq!(required.tools.len(), 1);
    assert_eq!(
        required.tool_choice,
        Some(JsonValue::String("required".to_owned()))
    );
}
