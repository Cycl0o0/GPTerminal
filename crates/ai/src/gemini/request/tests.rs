use gpterminal_core::settings::Effort;
use serde_json::json;

use super::*;
use crate::types::ProviderState;

const HYDROGEN: &str = "gemini-4-hydrogen";
const FLASH_LITE_2_5: &str = "gemini-2.5-flash-lite";

fn body(request: &ChatRequest) -> Value {
    serde_json::to_value(build(request).unwrap()).unwrap()
}

fn contents(model: &str, messages: Vec<Message>) -> Value {
    body(&ChatRequest::new(model, messages))["contents"].take()
}

/// An assistant turn as it is stored after Gemini produced it.
fn gemini_turn(text: &str, calls: Vec<ToolCall>, state: Value) -> Message {
    Message {
        provider_state: Some(ProviderState::new(ProviderKind::Gemini, state)),
        ..Message::assistant_tool_calls(text, calls)
    }
}

fn unsupported(request: &ChatRequest) -> (String, Option<String>) {
    match build(request).unwrap_err() {
        AiError::Unsupported {
            provider: ProviderKind::Gemini,
            feature,
            hint,
        } => (feature, hint),
        other => panic!("expected an unsupported-feature error, got {other:?}"),
    }
}

#[test]
fn the_system_prompt_is_the_system_instruction_and_not_a_turn() {
    let request = ChatRequest::new(
        HYDROGEN,
        vec![
            Message::system("You are a shell assistant."),
            Message::user("list files"),
            Message::system("Answer briefly."),
        ],
    );
    assert_eq!(
        body(&request),
        json!({
            "systemInstruction": {
                "parts": [{"text": "You are a shell assistant.\n\nAnswer briefly."}]
            },
            "contents": [{"role": "user", "parts": [{"text": "list files"}]}],
            "generationConfig": {"thinkingConfig": {"includeThoughts": true}}
        })
    );
}

#[test]
fn a_conversation_that_is_only_its_system_prompt_sends_the_prompt_as_the_user_turn() {
    // 3.x sent the filler `Hello` here and lost the prompt.
    let request = ChatRequest::new(HYDROGEN, vec![Message::system("Summarise the diff: +a -b")]);
    let body = body(&request);
    assert_eq!(
        body["contents"],
        json!([{"role": "user", "parts": [{"text": "Summarise the diff: +a -b"}]}])
    );
    assert_eq!(body.get("systemInstruction"), None);
}

#[test]
fn no_filler_turn_is_added_after_a_model_turn() {
    let sent = contents(
        HYDROGEN,
        vec![Message::user("hi"), Message::assistant("hello")],
    );
    assert_eq!(
        sent,
        json!([
            {"role": "user", "parts": [{"text": "hi"}]},
            {"role": "model", "parts": [{"text": "hello"}]}
        ])
    );
}

#[test]
fn an_image_is_sent_inline_in_its_place_among_the_text() {
    let image = Image::from_bytes("image/PNG", b"\x89PNG");
    let message = Message::user(vec![
        MessagePart::Image(image),
        MessagePart::Text("What does this screenshot show?".to_owned()),
    ]);
    assert_eq!(
        contents(HYDROGEN, vec![message]),
        json!([{"role": "user", "parts": [
            {"inlineData": {"mimeType": "image/png", "data": "iVBORw=="}},
            {"text": "What does this screenshot show?"}
        ]}])
    );
}

#[test]
fn every_documented_image_type_is_accepted() {
    for media_type in [
        "image/png",
        "image/jpeg",
        "image/webp",
        "image/heic",
        "image/heif",
    ] {
        let message = Message::user(vec![MessagePart::Image(Image::from_bytes(
            media_type, b"x",
        ))]);
        let sent = contents(HYDROGEN, vec![message]);
        assert_eq!(sent[0]["parts"][0]["inlineData"]["mimeType"], media_type);
    }
}

#[test]
fn an_image_the_api_cannot_read_is_refused_before_anything_is_sent() {
    let gif = Message::user(vec![
        MessagePart::Text("what is this".to_owned()),
        MessagePart::Image(Image::from_bytes("image/gif", b"GIF89a")),
    ]);
    let (feature, hint) = unsupported(&ChatRequest::new(HYDROGEN, vec![gif]));
    assert_eq!(feature, "an image of type image/gif");
    assert_eq!(
        hint.as_deref(),
        Some("convert it to PNG, JPEG, WebP, HEIC or HEIF")
    );

    let linked = Message::user(vec![MessagePart::Image(Image::from_url(
        "https://example.com/cat.png",
    ))]);
    let (feature, hint) = unsupported(&ChatRequest::new(HYDROGEN, vec![linked]));
    assert_eq!(feature, "an image given as a URL");
    assert_eq!(hint.as_deref(), Some("attach the image file itself"));
}

#[test]
fn a_tool_schema_reaches_the_api_as_it_is() {
    // What 3.x dropped on the way: `enum`, `format`, nested `required`,
    // `additionalProperties`, a union type, `$defs`.
    let schema = json!({
        "type": "object",
        "properties": {
            "mode": {"type": "string", "enum": ["fast", "safe"]},
            "limit": {"type": ["integer", "null"], "format": "int32", "default": 10},
            "target": {
                "type": "object",
                "properties": {"path": {"$ref": "#/$defs/path"}},
                "required": ["path"],
                "additionalProperties": false
            },
            "either": {"oneOf": [{"type": "string"}, {"type": "array", "items": {"type": "string"}}]}
        },
        "required": ["mode"],
        "additionalProperties": false,
        "$defs": {"path": {"type": "string", "minLength": 1}}
    });
    let mut request = ChatRequest::new(HYDROGEN, vec![Message::user("go")]);
    request.tools = vec![
        ToolDef::new("search", "Search the workspace", schema.clone()),
        ToolDef::new("ping", "", json!({"type": "object", "properties": {}})),
    ];
    assert_eq!(
        body(&request)["tools"],
        json!([{"functionDeclarations": [
            {"name": "search", "description": "Search the workspace", "parametersJsonSchema": schema},
            // The API wants a description; a tool registered without one
            // is described by its name.
            {"name": "ping", "description": "ping", "parametersJsonSchema": {"type": "object", "properties": {}}}
        ]}])
    );
}

#[test]
fn a_request_without_tools_declares_none() {
    let body = body(&ChatRequest::new(HYDROGEN, vec![Message::user("hi")]));
    assert_eq!(body.get("tools"), None);
    assert_eq!(body.get("continuationToken"), None);
}

#[test]
fn a_gemini_turn_goes_back_part_for_part_and_its_results_share_one_content() {
    let calls = vec![
        ToolCall::new("8f2b1a3c", "run_command", r#"{"command":"ls"}"#),
        ToolCall::new("9a0c4d2e", "read_file", r#"{"path":"a.txt"}"#),
    ];
    let turn = gemini_turn(
        "Let me look.",
        calls.clone(),
        json!({"parts": [
            {"text": {"bytes": 12}},
            {"call": {"id": "8f2b1a3c", "signature": "<Signature A>"}},
            {"call": {"id": "9a0c4d2e"}}
        ]}),
    );
    let sent = contents(
        HYDROGEN,
        vec![
            Message::user("what is in here?"),
            turn,
            Message::tool_result(&calls[0], "file1\nfile2"),
            Message::tool_error(&calls[1], "a.txt: no such file"),
        ],
    );
    assert_eq!(
        sent,
        json!([
            {"role": "user", "parts": [{"text": "what is in here?"}]},
            {"role": "model", "parts": [
                {"text": "Let me look."},
                {
                    "functionCall": {"id": "8f2b1a3c", "name": "run_command", "args": {"command": "ls"}},
                    "thoughtSignature": "<Signature A>"
                },
                {"functionCall": {"id": "9a0c4d2e", "name": "read_file", "args": {"path": "a.txt"}}}
            ]},
            // One content for both answers: one content each is rejected.
            {"role": "user", "parts": [
                {"functionResponse": {"id": "8f2b1a3c", "name": "run_command", "response": {"output": "file1\nfile2"}}},
                {"functionResponse": {"id": "9a0c4d2e", "name": "read_file", "response": {"error": "a.txt: no such file"}}}
            ]}
        ])
    );
}

#[test]
fn results_are_sent_in_the_order_of_their_calls() {
    let calls = vec![
        ToolCall::new("id-a", "first", "{}"),
        ToolCall::new("id-b", "second", "{}"),
    ];
    let turn = gemini_turn(
        "",
        calls.clone(),
        json!({"parts": [{"call": {"id": "id-a", "signature": "sig"}}, {"call": {"id": "id-b"}}]}),
    );
    let sent = contents(
        HYDROGEN,
        vec![
            Message::user("go"),
            turn,
            Message::tool_result(&calls[1], "two"),
            Message::tool_result(&calls[0], "one"),
        ],
    );
    assert_eq!(
        sent[2]["parts"],
        json!([
            {"functionResponse": {"id": "id-a", "name": "first", "response": {"output": "one"}}},
            {"functionResponse": {"id": "id-b", "name": "second", "response": {"output": "two"}}}
        ])
    );
}

#[test]
fn text_placed_around_a_call_keeps_its_place() {
    let call = ToolCall::new("id-a", "lookup", "{}");
    let turn = gemini_turn(
        "Before.After.",
        vec![call],
        json!({"parts": [
            {"text": {"bytes": 7}},
            {"call": {"id": "id-a", "signature": "sig"}},
            {"text": {"bytes": 6}}
        ]}),
    );
    assert_eq!(
        contents(HYDROGEN, vec![Message::user("go"), turn])[1]["parts"],
        json!([
            {"text": "Before."},
            {"functionCall": {"id": "id-a", "name": "lookup", "args": {}}, "thoughtSignature": "sig"},
            {"text": "After."}
        ])
    );
}

#[test]
fn a_signature_on_text_returns_on_a_part_of_its_own() {
    // A stream delivers the signature of a text answer on a last, empty
    // part. It must not be merged into the text before it.
    let turn = gemini_turn(
        "Hello world",
        vec![],
        json!({"parts": [{"text": {"bytes": 11}}, {"text": {"bytes": 0, "signature": "<Signature B>"}}]}),
    );
    assert_eq!(
        contents(HYDROGEN, vec![Message::user("hi"), turn])[1]["parts"],
        json!([{"text": "Hello world"}, {"text": "", "thoughtSignature": "<Signature B>"}])
    );

    // Without streaming it sits on the part that holds the text.
    let turn = gemini_turn(
        "Hello world",
        vec![],
        json!({"parts": [{"text": {"bytes": 11, "signature": "<Signature B>"}}]}),
    );
    assert_eq!(
        contents(HYDROGEN, vec![Message::user("hi"), turn])[1]["parts"],
        json!([{"text": "Hello world", "thoughtSignature": "<Signature B>"}])
    );
}

#[test]
fn text_changed_since_it_arrived_keeps_every_signature() {
    // Redaction masked a secret, so the recorded lengths no longer fit. The
    // text goes where the first run was; the signed parts stay in place.
    let call = ToolCall::new("id-a", "lookup", "{}");
    let turn = gemini_turn(
        "The key is «REDACTED». Done.",
        vec![call],
        json!({"parts": [
            {"text": {"bytes": 40}},
            {"call": {"id": "id-a", "signature": "<Signature A>"}},
            {"text": {"bytes": 6}},
            {"text": {"bytes": 0, "signature": "<Signature B>"}}
        ]}),
    );
    assert_eq!(
        contents(HYDROGEN, vec![Message::user("go"), turn])[1]["parts"],
        json!([
            {"text": "The key is «REDACTED». Done."},
            {"functionCall": {"id": "id-a", "name": "lookup", "args": {}}, "thoughtSignature": "<Signature A>"},
            {"text": "", "thoughtSignature": "<Signature B>"}
        ])
    );
}

#[test]
fn recorded_lengths_that_cut_a_character_are_not_used() {
    // Same byte length as recorded, but the seam falls inside `é`.
    let turn = gemini_turn(
        "aé",
        vec![],
        json!({"parts": [{"text": {"bytes": 2, "signature": "s1"}}, {"text": {"bytes": 1, "signature": "s2"}}]}),
    );
    assert_eq!(
        contents(HYDROGEN, vec![Message::user("hi"), turn])[1]["parts"],
        json!([{"text": "aé", "thoughtSignature": "s1"}, {"text": "", "thoughtSignature": "s2"}])
    );
}

#[test]
fn a_call_dropped_from_the_turn_does_not_move_the_signatures() {
    // The stored turn lost its first call. The second one keeps its own id
    // and does not inherit the first one's signature.
    let kept = ToolCall::new("id-b", "second", "{}");
    let turn = gemini_turn(
        "",
        vec![kept.clone()],
        json!({"parts": [
            {"call": {"id": "id-a", "signature": "<Signature A>"}},
            {"call": {"id": "id-b"}}
        ]}),
    );
    let sent = contents(
        HYDROGEN,
        vec![Message::user("go"), turn, Message::tool_result(&kept, "ok")],
    );
    assert_eq!(
        sent[1]["parts"],
        json!([{
            "functionCall": {"id": "id-b", "name": "second", "args": {}},
            "thoughtSignature": "skip_thought_signature_validator"
        }])
    );
    assert_eq!(
        sent[2]["parts"],
        json!([{"functionResponse": {"id": "id-b", "name": "second", "response": {"output": "ok"}}}])
    );
}

#[test]
fn calls_gemini_gave_no_id_are_found_by_position_and_sent_without_one() {
    // Gemini 2.5 sends no ids; the ones in the stored turn were made up
    // here and are not Gemini's to get back.
    let calls = vec![
        ToolCall::new("call_00000000deadbeef_0", "first", r#"{"n":1}"#),
        ToolCall::new("call_00000000deadbeef_1", "second", r#"{"n":2}"#),
    ];
    let turn = gemini_turn(
        "",
        calls.clone(),
        json!({"parts": [{"call": {"signature": "<Signature A>"}}, {"call": {}}]}),
    );
    let sent = contents(
        FLASH_LITE_2_5,
        vec![
            Message::user("go"),
            turn,
            Message::tool_result(&calls[0], "one"),
            Message::tool_result(&calls[1], "two"),
        ],
    );
    assert_eq!(
        sent[1]["parts"],
        json!([
            {"functionCall": {"name": "first", "args": {"n": 1}}, "thoughtSignature": "<Signature A>"},
            {"functionCall": {"name": "second", "args": {"n": 2}}}
        ])
    );
    assert_eq!(
        sent[2]["parts"],
        json!([
            {"functionResponse": {"name": "first", "response": {"output": "one"}}},
            {"functionResponse": {"name": "second", "response": {"output": "two"}}}
        ])
    );
}

#[test]
fn positions_mean_nothing_once_a_call_without_an_id_was_dropped() {
    let kept = ToolCall::new("call_00000000deadbeef_1", "second", "{}");
    let turn = gemini_turn(
        "",
        vec![kept],
        json!({"parts": [{"call": {"signature": "<Signature A>"}}, {"call": {}}]}),
    );
    assert_eq!(
        contents(FLASH_LITE_2_5, vec![Message::user("go"), turn])[1]["parts"],
        json!([{"functionCall": {"name": "second", "args": {}}}])
    );
}

/// A tool round as Anthropic left it in a session that now continues here.
fn foreign_round() -> Vec<Message> {
    let calls = vec![
        ToolCall::new("toolu_01A", "run_command", r#"{"command":"ls"}"#),
        ToolCall::new("toolu_01B", "run_command", r#"{"command":"pwd"}"#),
    ];
    let turn = Message {
        provider_state: Some(ProviderState::new(
            ProviderKind::Anthropic,
            json!({"blocks": [{"type": "thinking", "thinking": "...", "signature": "anthropic-signature"}]}),
        )),
        ..Message::assistant_tool_calls("Checking.", calls.clone())
    };
    vec![
        Message::user("where am I?"),
        turn,
        Message::tool_result(&calls[0], "src"),
        Message::tool_result(&calls[1], "/work"),
    ]
}

#[test]
fn a_turn_from_another_provider_is_sent_unsigned_and_without_its_ids() {
    let sent = contents(HYDROGEN, foreign_round());
    assert_eq!(
        sent[1]["parts"],
        json!([
            {"text": "Checking."},
            // Only the first call of a step is checked for a signature.
            {
                "functionCall": {"name": "run_command", "args": {"command": "ls"}},
                "thoughtSignature": "skip_thought_signature_validator"
            },
            {"functionCall": {"name": "run_command", "args": {"command": "pwd"}}}
        ])
    );
    assert_eq!(
        sent[2]["parts"],
        json!([
            {"functionResponse": {"name": "run_command", "response": {"output": "src"}}},
            {"functionResponse": {"name": "run_command", "response": {"output": "/work"}}}
        ])
    );
    let text = sent.to_string();
    assert!(!text.contains("anthropic-signature"), "{text}");
    assert!(!text.contains("toolu_"), "{text}");
}

#[test]
fn a_model_that_checks_no_signatures_is_sent_no_stand_in() {
    let sent = contents(FLASH_LITE_2_5, foreign_round());
    assert_eq!(
        sent[1]["parts"],
        json!([
            {"text": "Checking."},
            {"functionCall": {"name": "run_command", "args": {"command": "ls"}}},
            {"functionCall": {"name": "run_command", "args": {"command": "pwd"}}}
        ])
    );
}

#[test]
fn a_routed_legacy_id_gets_the_request_its_serving_model_takes() {
    // A session resumed in the middle of a tool round under an id that a
    // Gemini 3 model now answers. That model rejects a call without a
    // signature and a thinking budget, and `gemini-3.8-flash` no longer
    // reads the temperature an old config file still holds.
    let mut request = ChatRequest::new("gemini-2.5-pro", foreign_round());
    request.temperature = Some(0.7);
    request.effort = Effort::High;
    request.max_tokens = Some(8_192);
    let sent = body(&request);
    assert_eq!(
        sent["contents"][1]["parts"][1],
        json!({
            "functionCall": {"name": "run_command", "args": {"command": "ls"}},
            "thoughtSignature": "skip_thought_signature_validator"
        })
    );
    assert_eq!(
        sent["generationConfig"],
        json!({
            "maxOutputTokens": 8_192 + 32_768,
            "thinkingConfig": {"thinkingLevel": "high", "includeThoughts": true}
        })
    );

    request.model = "gemini-2.5-flash".to_owned();
    let sent = body(&request);
    assert_eq!(
        sent["contents"][1]["parts"][1]["thoughtSignature"],
        "skip_thought_signature_validator"
    );
    assert_eq!(
        sent["generationConfig"],
        json!({
            "maxOutputTokens": 8_192 + 32_768,
            // `gemini-3.5-flash-lite` is older than 3.6 and still reads it.
            "temperature": 0.7,
            "thinkingConfig": {"thinkingLevel": "high", "includeThoughts": true}
        })
    );
}

#[test]
fn state_in_a_shape_this_version_does_not_write_is_ignored() {
    let call = ToolCall::new("id-a", "lookup", "{}");
    let turn = gemini_turn("Looking.", vec![call], json!({"signatures": ["old"]}));
    assert_eq!(
        contents(HYDROGEN, vec![Message::user("go"), turn])[1]["parts"],
        json!([
            {"text": "Looking."},
            {"functionCall": {"name": "lookup", "args": {}}, "thoughtSignature": "skip_thought_signature_validator"}
        ])
    );
}

#[test]
fn arguments_that_are_no_json_object_are_sent_as_an_empty_one() {
    let calls = vec![
        ToolCall::new("a", "cut_off", r#"{"path": "src/ma"#),
        ToolCall::new("b", "a_string", r#""ls""#),
        ToolCall::new("c", "none", ""),
    ];
    let turn = Message::assistant_tool_calls("", calls);
    let sent = contents(FLASH_LITE_2_5, vec![Message::user("go"), turn]);
    assert_eq!(
        sent[1]["parts"],
        json!([
            {"functionCall": {"name": "cut_off", "args": {}}},
            {"functionCall": {"name": "a_string", "args": {}}},
            {"functionCall": {"name": "none", "args": {}}}
        ])
    );
}

#[test]
fn a_result_is_named_after_its_call_or_else_by_itself() {
    let call = ToolCall::new("call_0", "read_file", "{}");
    // A session stored without `name` on the tool message.
    let unnamed = Message {
        name: None,
        ..Message::tool_result(&call, "contents")
    };
    let sent = contents(
        FLASH_LITE_2_5,
        vec![
            Message::user("go"),
            Message::assistant_tool_calls("", vec![call.clone()]),
            unnamed,
        ],
    );
    assert_eq!(sent[2]["parts"][0]["functionResponse"]["name"], "read_file");

    // A result whose call is not in the turn before it still has its name.
    let stray = Message::tool_result(&ToolCall::new("elsewhere", "glob", "{}"), "a.rs");
    let sent = contents(FLASH_LITE_2_5, vec![Message::user("go"), stray]);
    assert_eq!(
        sent[1],
        json!({"role": "user", "parts": [
            {"functionResponse": {"name": "glob", "response": {"output": "a.rs"}}}
        ]})
    );
}

#[test]
fn a_result_that_names_no_tool_is_refused() {
    let nameless = Message {
        name: None,
        ..Message::tool_result(&ToolCall::new("elsewhere", "glob", "{}"), "a.rs")
    };
    let request = ChatRequest::new(HYDROGEN, vec![Message::user("go"), nameless]);
    assert_eq!(unsupported(&request).0, "a tool result that names no tool");
}

#[test]
fn an_image_in_a_tool_result_is_refused_rather_than_dropped() {
    let call = ToolCall::new("id-a", "screenshot", "{}");
    let result = Message {
        content: MessageContent::Parts(vec![
            MessagePart::Text("captured".to_owned()),
            MessagePart::Image(Image::from_bytes("image/png", b"x")),
        ]),
        ..Message::tool_result(&call, "")
    };
    let request = ChatRequest::new(
        HYDROGEN,
        vec![
            Message::user("go"),
            Message::assistant_tool_calls("", vec![call]),
            result,
        ],
    );
    assert_eq!(unsupported(&request).0, "an image in a tool result");
}

#[test]
fn a_system_message_between_two_results_does_not_split_them() {
    let calls = vec![
        ToolCall::new("id-a", "one", "{}"),
        ToolCall::new("id-b", "two", "{}"),
    ];
    let request = ChatRequest::new(
        FLASH_LITE_2_5,
        vec![
            Message::user("go"),
            Message::assistant_tool_calls("", calls.clone()),
            Message::tool_result(&calls[0], "1"),
            Message::system("Stay in the workspace."),
            Message::tool_result(&calls[1], "2"),
            Message::system("Be brief."),
            Message::user("and now?"),
        ],
    );
    let body = body(&request);
    assert_eq!(
        body["systemInstruction"],
        json!({"parts": [{"text": "Stay in the workspace.\n\nBe brief."}]})
    );
    assert_eq!(
        body["contents"].as_array().unwrap()[2..],
        [
            json!({"role": "user", "parts": [
                {"functionResponse": {"name": "one", "response": {"output": "1"}}},
                {"functionResponse": {"name": "two", "response": {"output": "2"}}}
            ]}),
            json!({"role": "user", "parts": [{"text": "and now?"}]})
        ]
    );
}

#[test]
fn results_of_different_turns_stay_in_different_contents() {
    let first = ToolCall::new("id-a", "one", "{}");
    let second = ToolCall::new("id-b", "two", "{}");
    let sent = contents(
        FLASH_LITE_2_5,
        vec![
            Message::user("go"),
            Message::assistant_tool_calls("", vec![first.clone()]),
            Message::tool_result(&first, "1"),
            Message::assistant_tool_calls("", vec![second.clone()]),
            Message::tool_result(&second, "2"),
        ],
    );
    let roles: Vec<&str> = sent
        .as_array()
        .unwrap()
        .iter()
        .map(|content| content["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["user", "model", "user", "model", "user"]);
    assert_eq!(sent[2]["parts"].as_array().unwrap().len(), 1);
    assert_eq!(sent[4]["parts"][0]["functionResponse"]["name"], "two");
}

#[test]
fn messages_that_say_nothing_are_left_out() {
    let sent = contents(
        HYDROGEN,
        vec![
            Message::user(""),
            Message::assistant(""),
            Message::user(vec![MessagePart::Text(String::new())]),
            Message::user("hello"),
        ],
    );
    assert_eq!(
        sent,
        json!([{"role": "user", "parts": [{"text": "hello"}]}])
    );
}

#[test]
fn a_request_with_nothing_to_send_is_refused() {
    for messages in [
        vec![],
        vec![Message::user("")],
        vec![Message::user(vec![MessagePart::Text(String::new())])],
        vec![Message::system(""), Message::assistant("")],
    ] {
        let request = ChatRequest::new(HYDROGEN, messages);
        assert_eq!(
            unsupported(&request),
            ("a request without any content".to_owned(), None),
            "{:?}",
            request.messages
        );
    }
    assert_eq!(
        build(&ChatRequest::new(HYDROGEN, vec![Message::user("")]))
            .unwrap_err()
            .to_string(),
        "a request without any content is not supported with gemini"
    );
}

fn generation_config(request: &ChatRequest) -> Value {
    body(request)["generationConfig"].take()
}

#[test]
fn the_output_cap_is_the_visible_budget_plus_room_to_think() {
    // 3.x sent 8192 as the whole cap, and thinking used it up before the
    // first word of the answer.
    let mut request = ChatRequest::new(HYDROGEN, vec![Message::user("hi")]);
    request.max_tokens = Some(8_192);
    assert_eq!(
        generation_config(&request)["maxOutputTokens"],
        8_192 + 32_768
    );

    request.effort = Effort::Low;
    assert_eq!(
        generation_config(&request)["maxOutputTokens"],
        8_192 + 4_096
    );

    // Above what one request returns: Gemini 4 continues the answer.
    request.effort = Effort::Max;
    assert_eq!(
        generation_config(&request)["maxOutputTokens"],
        8_192 + 65_536
    );

    request.model = "gemini-2.0-flash".to_owned();
    assert_eq!(
        generation_config(&request),
        json!({"maxOutputTokens": 8_192}),
        "a model that does not think needs no room for it"
    );
}

#[test]
fn without_a_budget_the_cap_is_left_to_the_api() {
    let mut request = ChatRequest::new(HYDROGEN, vec![Message::user("hi")]);
    request.effort = Effort::High;
    assert_eq!(
        generation_config(&request),
        json!({"thinkingConfig": {"thinkingLevel": "high", "includeThoughts": true}})
    );
}

#[test]
fn effort_is_asked_in_the_form_the_model_takes() {
    let mut request = ChatRequest::new(HYDROGEN, vec![Message::user("hi")]);
    request.effort = Effort::Max;
    assert_eq!(
        generation_config(&request)["thinkingConfig"],
        json!({"thinkingLevel": "xhigh", "includeThoughts": true})
    );

    // Gemini 4 rejects `minimal`.
    request.effort = Effort::Minimal;
    assert_eq!(
        generation_config(&request)["thinkingConfig"],
        json!({"thinkingLevel": "low", "includeThoughts": true})
    );

    request.model = "models/gemini-4-carbon".to_owned();
    request.effort = Effort::Max;
    assert_eq!(
        generation_config(&request)["thinkingConfig"],
        json!({"thinkingLevel": "high", "includeThoughts": true})
    );

    request.model = FLASH_LITE_2_5.to_owned();
    request.effort = Effort::Medium;
    assert_eq!(
        generation_config(&request)["thinkingConfig"],
        json!({"thinkingBudget": 8_192, "includeThoughts": true})
    );

    // No effort: the model's default, with the summaries still asked for.
    request.effort = Effort::None;
    assert_eq!(
        generation_config(&request)["thinkingConfig"],
        json!({"includeThoughts": true})
    );
}

#[test]
fn a_model_without_thinking_and_without_settings_gets_no_generation_config() {
    let request = ChatRequest::new("gemini-2.0-flash", vec![Message::user("hi")]);
    assert_eq!(body(&request).get("generationConfig"), None);
}

#[test]
fn temperature_is_sent_only_where_it_is_still_read_and_zero_counts() {
    let mut request = ChatRequest::new(FLASH_LITE_2_5, vec![Message::user("hi")]);
    request.temperature = Some(0.0);
    assert_eq!(generation_config(&request)["temperature"], json!(0.0));
    request.temperature = Some(0.7);
    assert_eq!(generation_config(&request)["temperature"], json!(0.7));

    // An old config file still says 0.7; Gemini 4 is announced to reject it.
    request.model = HYDROGEN.to_owned();
    assert_eq!(generation_config(&request).get("temperature"), None);
    request.model = "gemini-3.6-flash".to_owned();
    assert_eq!(generation_config(&request).get("temperature"), None);
}

#[test]
fn json_mode_is_asked_for_unless_tools_are_offered() {
    let mut request = ChatRequest::new(HYDROGEN, vec![Message::user("hi")]);
    request.json = true;
    assert_eq!(
        generation_config(&request)["responseMimeType"],
        "application/json"
    );

    request.tools = vec![ToolDef::new("ping", "Ping", json!({"type": "object"}))];
    assert_eq!(generation_config(&request).get("responseMimeType"), None);
}

#[test]
fn a_continuation_token_is_a_top_level_field() {
    let mut body = build(&ChatRequest::new(HYDROGEN, vec![Message::user("hi")])).unwrap();
    let first = serde_json::to_value(&body).unwrap();
    body.continuation_token = Some("token-1".to_owned());
    let mut second = serde_json::to_value(&body).unwrap();
    assert_eq!(second["continuationToken"], "token-1");
    // Nothing else differs between the hops.
    second.as_object_mut().unwrap().remove("continuationToken");
    assert_eq!(first, second);
}
