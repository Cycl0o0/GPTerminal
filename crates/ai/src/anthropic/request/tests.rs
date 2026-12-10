use gpterminal_core::settings::Effort;
use serde_json::{Value, json};

use super::*;
use crate::types::{ProviderState, ToolCall};

const VENDOR: Options = Options {
    vendor_endpoint: true,
    replay_thinking: true,
};

const GATEWAY: Options = Options {
    vendor_endpoint: false,
    replay_thinking: true,
};

fn request(model: &str, messages: Vec<Message>) -> ChatRequest {
    ChatRequest::new(model, messages)
}

fn body(request: &ChatRequest) -> Value {
    serde_json::to_value(build(request, VENDOR).unwrap()).unwrap()
}

/// The messages of the body, without cache markers: where those go is
/// tested on its own.
fn messages(request: &ChatRequest) -> Value {
    fn strip(value: &mut Value) {
        match value {
            Value::Object(map) => {
                map.remove("cache_control");
                map.values_mut().for_each(strip);
            }
            Value::Array(items) => items.iter_mut().for_each(strip),
            _ => {}
        }
    }
    let mut messages = body(request)["messages"].take();
    strip(&mut messages);
    messages
}

fn with_state(message: Message, blocks: Value) -> Message {
    Message {
        provider_state: Some(ProviderState::new(
            ProviderKind::Anthropic,
            json!({ "blocks": blocks }),
        )),
        ..message
    }
}

fn weather_tool() -> ToolDef {
    ToolDef::new(
        "get_weather",
        "Get the weather",
        json!({"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}),
    )
}

#[test]
fn a_single_question_is_the_whole_body() {
    let request = request(
        "claude-haiku-4-5",
        vec![
            Message::system("Be brief."),
            Message::user("What is a monad?"),
        ],
    );
    assert_eq!(
        body(&request),
        json!({
            "model": "claude-haiku-4-5",
            "max_tokens": 64000,
            "stream": true,
            "system": [{"type": "text", "text": "Be brief."}],
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "What is a monad?"}]},
            ],
        })
    );
}

#[test]
fn system_messages_form_the_system_prompt_wherever_they_sit() {
    let request = request(
        "claude-haiku-4-5",
        vec![
            Message::system("First rule."),
            Message::user("hi"),
            Message::system("Second rule."),
        ],
    );
    let body = body(&request);
    assert_eq!(
        body["system"],
        json!([{"type": "text", "text": "First rule.\n\nSecond rule."}])
    );
    assert_eq!(
        body["messages"],
        json!([{"role": "user", "content": [{"type": "text", "text": "hi"}]}])
    );

    for unset in [
        vec![],
        vec![Message::system("")],
        vec![Message::system("  \n ")],
    ] {
        let mut messages = unset;
        messages.push(Message::user("hi"));
        let bare = self::body(&self::request("claude-haiku-4-5", messages));
        assert!(bare.get("system").is_none(), "{bare}");
    }
}

#[test]
fn a_request_with_nothing_to_answer_is_refused_before_sending() {
    for messages in [
        vec![],
        vec![Message::system("Be brief.")],
        vec![Message::system("Be brief."), Message::user(" \n")],
        vec![Message::assistant("")],
    ] {
        let request = request("claude-sonnet-5-5", messages);
        let error = build(&request, VENDOR).unwrap_err();
        assert_eq!(
            error.to_string(),
            "a request without a message to answer is not supported with anthropic",
            "{:?}",
            request.messages
        );
        assert_eq!(error.kind(), "unsupported");
        assert_eq!(error.hint().as_deref(), Some("send some text or an image"));
    }
}

#[test]
fn the_results_of_one_turn_share_one_user_message_ahead_of_its_text() {
    let list = ToolCall::new("toolu_01A", "run_command", r#"{"command":"ls"}"#);
    let read = ToolCall::new("toolu_01B", "run_command", r#"{"command":"cat x"}"#);
    let request = request(
        "claude-haiku-4-5",
        vec![
            Message::user("Look around."),
            Message::assistant_tool_calls("Let me check.", vec![list.clone(), read.clone()]),
            Message::tool_result(&list, "file1\nfile2"),
            Message::tool_error(&read, "cat: x: No such file"),
            Message::user("Never mind the second one."),
        ],
    );
    assert_eq!(
        messages(&request),
        json!([
            {"role": "user", "content": [{"type": "text", "text": "Look around."}]},
            {"role": "assistant", "content": [
                {"type": "text", "text": "Let me check."},
                {"type": "tool_use", "id": "toolu_01A", "name": "run_command", "input": {"command": "ls"}},
                {"type": "tool_use", "id": "toolu_01B", "name": "run_command", "input": {"command": "cat x"}},
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_01A", "content": "file1\nfile2"},
                {"type": "tool_result", "tool_use_id": "toolu_01B", "content": "cat: x: No such file", "is_error": true},
                {"type": "text", "text": "Never mind the second one."},
            ]},
        ])
    );
}

#[test]
fn results_move_ahead_of_text_that_was_stored_before_them() {
    let call = ToolCall::new("toolu_1", "probe", "{}");
    let request = request(
        "claude-haiku-4-5",
        vec![
            Message::user("go"),
            Message::assistant_tool_calls("", vec![call.clone()]),
            Message::user("still there?"),
            Message::tool_result(&call, "done"),
        ],
    );
    assert_eq!(
        messages(&request)[2],
        json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "content": "done"},
            {"type": "text", "text": "still there?"},
        ]})
    );
}

#[test]
fn a_failure_without_a_message_still_tells_the_model_it_failed() {
    let call = ToolCall::new("toolu_1", "probe", "{}");
    for said in ["", " \n"] {
        let request = request(
            "claude-haiku-4-5",
            vec![
                Message::user("go"),
                Message::assistant_tool_calls("", vec![call.clone()]),
                Message::tool_error(&call, said),
            ],
        );
        assert_eq!(
            messages(&request)[2]["content"][0],
            json!({
                "type": "tool_result",
                "tool_use_id": "toolu_1",
                "content": "The tool failed without an error message.",
                "is_error": true,
            }),
            "{said:?}"
        );
    }
}

#[test]
fn a_result_can_be_empty_or_carry_an_image() {
    let call = ToolCall::new("toolu_1", "screenshot", "{}");
    let silent = Message::tool_result(&call, "");
    let line_break = Message::tool_result(&call, "\n");
    let picture = Message {
        content: Content::Parts(vec![
            Part::Text("the screen".into()),
            Part::Image(Image::from_bytes("image/png", b"png")),
        ]),
        ..Message::tool_result(&call, "")
    };
    for (result, expected) in [
        (
            silent,
            json!({"type": "tool_result", "tool_use_id": "toolu_1"}),
        ),
        (
            line_break,
            json!({"type": "tool_result", "tool_use_id": "toolu_1"}),
        ),
        (
            picture,
            json!({"type": "tool_result", "tool_use_id": "toolu_1", "content": [
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "cG5n"}},
                {"type": "text", "text": "the screen"},
            ]}),
        ),
    ] {
        let request = request(
            "claude-haiku-4-5",
            vec![
                Message::user("go"),
                Message::assistant_tool_calls("", vec![call.clone()]),
                result,
            ],
        );
        assert_eq!(messages(&request)[2]["content"][0], expected);
    }
}

#[test]
fn images_are_sent_ahead_of_the_text_that_asks_about_them() {
    let request = request(
        "claude-sonnet-5-5",
        vec![Message::user(vec![
            Part::Text("What do these show?".into()),
            Part::Image(Image::from_bytes("image/png", b"png")),
            Part::Image(Image::from_url("data:image/JPG;base64,anBn")),
            Part::Image(Image::from_url("https://example.com/cat.webp")),
        ])],
    );
    assert_eq!(
        messages(&request),
        json!([{"role": "user", "content": [
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "cG5n"}},
            {"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": "anBn"}},
            {"type": "image", "source": {"type": "url", "url": "https://example.com/cat.webp"}},
            {"type": "text", "text": "What do these show?"},
        ]}])
    );
}

#[test]
fn parts_that_alternate_between_text_and_images_keep_their_order() {
    let image = |name: &str| Part::Image(Image::from_url(format!("https://example.com/{name}")));
    let text = |text: &str| Part::Text(text.to_owned());
    let sent = |parts: Vec<Part>| -> Vec<String> {
        let request = request("claude-sonnet-5-5", vec![Message::user(parts)]);
        messages(&request)[0]["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|block| match block["type"].as_str().unwrap() {
                "text" => block["text"].as_str().unwrap().to_owned(),
                _ => block["source"]["url"]
                    .as_str()
                    .unwrap()
                    .rsplit('/')
                    .next()
                    .unwrap()
                    .to_owned(),
            })
            .collect()
    };
    assert_eq!(
        sent(vec![
            text("Image 1:"),
            image("one"),
            text("Image 2:"),
            image("two"),
            text("Which is darker?"),
        ]),
        ["Image 1:", "one", "Image 2:", "two", "Which is darker?"]
    );
    assert_eq!(
        sent(vec![image("before"), text("became"), image("after")]),
        ["before", "became", "after"]
    );
    assert_eq!(
        sent(vec![image("one"), text("What is this?")]),
        ["one", "What is this?"]
    );
    // Blank text between a question and its images does not keep them apart.
    assert_eq!(
        sent(vec![
            text("Compare."),
            text("\n"),
            image("one"),
            image("two")
        ]),
        ["one", "two", "Compare."]
    );
}

#[test]
fn an_image_format_the_api_cannot_read_is_refused_before_sending() {
    let request = request(
        "claude-sonnet-5-5",
        vec![Message::user(vec![
            Part::Text("Read this scan.".into()),
            Part::Image(Image::from_bytes("image/tiff", b"II*")),
        ])],
    );
    let error = build(&request, VENDOR).unwrap_err();
    assert_eq!(
        error.to_string(),
        "an image of type `image/tiff` is not supported with anthropic"
    );
    assert_eq!(
        error.hint().as_deref(),
        Some("convert the image to PNG, JPEG, GIF or WebP")
    );
    assert_eq!(error.kind(), "unsupported");
}

#[test]
fn tool_schemas_are_sent_as_they_are() {
    let rich = json!({
        "type": "object",
        "properties": {
            "mode": {"enum": ["fast", "slow"], "description": "How"},
            "target": {"oneOf": [{"$ref": "#/$defs/path"}, {"type": "null"}]},
        },
        "required": ["mode"],
        "additionalProperties": false,
        "$defs": {"path": {"type": "string", "format": "uri"}},
    });
    let bare = json!({"type": "object"});
    let mut request = request("claude-haiku-4-5", vec![Message::user("go")]);
    request.tools = vec![
        ToolDef::new("rich", "A tool with a full schema", rich.clone()),
        ToolDef::new("bare", "", bare.clone()),
        ToolDef::new("null", "Declares nothing", Value::Null),
        ToolDef::new("empty", "Declares nothing", json!({})),
    ];
    let tools = body(&request)["tools"].take();
    assert_eq!(tools[0]["input_schema"], rich);
    assert_eq!(tools[0]["name"], "rich");
    assert_eq!(tools[0]["description"], "A tool with a full schema");
    assert_eq!(tools[1]["input_schema"], bare);
    assert!(tools[1].get("description").is_none());
    let nothing = json!({"type": "object", "properties": {}});
    assert_eq!(tools[2]["input_schema"], nothing);
    assert_eq!(tools[3]["input_schema"], nothing);
}

#[test]
fn tool_input_streams_eagerly_only_from_anthropic_itself() {
    let mut request = request("claude-sonnet-5-5", vec![Message::user("go")]);
    request.tools = vec![weather_tool()];
    let tools =
        |options| serde_json::to_value(build(&request, options).unwrap()).unwrap()["tools"].take();
    assert_eq!(tools(VENDOR)[0]["eager_input_streaming"], true);
    assert!(tools(GATEWAY)[0].get("eager_input_streaming").is_none());
}

#[test]
fn sampling_parameters_and_json_mode_never_reach_the_wire() {
    for model in ["claude-sonnet-5-5", "claude-opus-4-6", "claude-haiku-4-5"] {
        let plain = request(model, vec![Message::user("go")]);
        for temperature in [Some(0.7), Some(0.0), Some(1.0)] {
            let asked = ChatRequest {
                temperature,
                json: true,
                session: Some("chat-1".into()),
                ..plain.clone()
            };
            let sent = body(&asked);
            assert_eq!(sent, body(&plain), "{model} at {temperature:?}");
            for field in ["temperature", "top_p", "top_k", "output_format"] {
                assert!(sent.get(field).is_none(), "{model} sends {field}");
            }
        }
    }
}

#[test]
fn thinking_effort_and_cap_follow_the_model() {
    let adaptive = json!({"type": "adaptive", "display": "summarized"});
    for (model, effort, max_tokens, thinking, output_config, cap) in [
        (
            "claude-sonnet-5-5",
            Effort::None,
            None,
            adaptive.clone(),
            Value::Null,
            64_000,
        ),
        (
            "claude-sonnet-5-5",
            Effort::Minimal,
            Some(4_096),
            adaptive.clone(),
            json!({"effort": "low"}),
            12_096,
        ),
        (
            "claude-opus-5-5",
            Effort::Max,
            Some(100_000),
            adaptive.clone(),
            json!({"effort": "max"}),
            128_000,
        ),
        (
            "claude-fable-5-2",
            Effort::High,
            Some(8_192),
            adaptive.clone(),
            json!({"effort": "high"}),
            40_192,
        ),
        (
            "claude-opus-4-8",
            Effort::None,
            Some(8_192),
            Value::Null,
            Value::Null,
            8_192,
        ),
        (
            "claude-opus-4-8",
            Effort::Medium,
            Some(8_192),
            adaptive.clone(),
            json!({"effort": "medium"}),
            24_192,
        ),
        (
            "claude-opus-4-5",
            Effort::Max,
            None,
            Value::Null,
            json!({"effort": "high"}),
            64_000,
        ),
        (
            "claude-haiku-4-5",
            Effort::High,
            Some(90_000),
            Value::Null,
            Value::Null,
            64_000,
        ),
        (
            "claude-opus-7",
            Effort::Low,
            None,
            adaptive.clone(),
            json!({"effort": "low"}),
            64_000,
        ),
    ] {
        let sent = body(&ChatRequest {
            effort,
            max_tokens,
            ..request(model, vec![Message::user("go")])
        });
        let field = |name: &str| sent.get(name).cloned().unwrap_or(Value::Null);
        assert_eq!(field("thinking"), thinking, "{model} at {effort}");
        assert_eq!(field("output_config"), output_config, "{model} at {effort}");
        assert_eq!(field("max_tokens"), cap, "{model} at {effort}");
        // Whatever the cap, the answer is asked for as a stream. 3.x made
        // one-shot calls unstreamed, which its SDK refused above 21,333
        // tokens.
        assert_eq!(field("stream"), true, "{model} at {effort}");
    }
}

/// The turn the API streams in `stream::tests`: thinking, text, a progress
/// note in a second thinking block with no summary, more text, two calls.
fn thinking_turn() -> Message {
    with_state(
        Message::assistant_tool_calls(
            "Let me look.\n\nTwo files matter.",
            vec![
                ToolCall::new("toolu_01A", "read_file", r#"{"path":"b.rs","limit":40}"#),
                ToolCall::new("toolu_01B", "read_file", r#"{"path":"a.rs"}"#),
            ],
        ),
        json!([
            {"type": "thinking", "thinking": "The user wants a review.", "signature": "EqQBCgIYAhIM1gbc=="},
            {"type": "text", "len": 12},
            {"type": "thinking", "thinking": "", "signature": "ErUBCkYIBRgC"},
            {"type": "redacted_thinking", "data": "EmwKAhgBEgy3va3pzix"},
            {"type": "text", "len": 17},
            {"type": "tool_use"},
            {"type": "tool_use"},
        ]),
    )
}

#[test]
fn a_turn_goes_back_block_for_block_with_its_thinking_untouched() {
    let request = request(
        "claude-sonnet-5-5",
        vec![Message::user("Review this."), thinking_turn()],
    );
    assert_eq!(
        messages(&request)[1],
        json!({"role": "assistant", "content": [
            {"type": "thinking", "thinking": "The user wants a review.", "signature": "EqQBCgIYAhIM1gbc=="},
            {"type": "text", "text": "Let me look."},
            {"type": "thinking", "thinking": "", "signature": "ErUBCkYIBRgC"},
            {"type": "redacted_thinking", "data": "EmwKAhgBEgy3va3pzix"},
            {"type": "text", "text": "Two files matter."},
            {"type": "tool_use", "id": "toolu_01A", "name": "read_file", "input": {"path": "b.rs", "limit": 40}},
            {"type": "tool_use", "id": "toolu_01B", "name": "read_file", "input": {"path": "a.rs"}},
        ]})
    );
    assert!(build(&request, VENDOR).unwrap().replays_thinking());
}

#[test]
fn thinking_can_be_left_out_of_the_whole_conversation() {
    let request = request(
        "claude-sonnet-5-5",
        vec![Message::user("Review this."), thinking_turn()],
    );
    let plain = build(
        &request,
        Options {
            replay_thinking: false,
            ..VENDOR
        },
    )
    .unwrap();
    assert!(!plain.replays_thinking());
    let types: Vec<String> = serde_json::to_value(&plain).unwrap()["messages"][1]["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|block| block["type"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(types, ["text", "text", "tool_use", "tool_use"]);
}

#[test]
fn tool_input_keeps_the_key_order_the_model_wrote() {
    let request = request(
        "claude-sonnet-5-5",
        vec![Message::user("Review this."), thinking_turn()],
    );
    let sent = serde_json::to_string(&build(&request, VENDOR).unwrap()).unwrap();
    assert!(
        sent.contains(r#""input":{"path":"b.rs","limit":40}"#),
        "{sent}"
    );
}

#[test]
fn arguments_that_are_not_an_object_go_back_as_an_empty_one() {
    let cut = ToolCall::new("toolu_1", "write_file", r#"{"path":"a.txt","content":"hel"#);
    let none = ToolCall::new("toolu_2", "list", "");
    let request = request(
        "claude-haiku-4-5",
        vec![
            Message::user("go"),
            Message::assistant_tool_calls("", vec![cut.clone(), none.clone()]),
            Message::tool_error(&cut, "the arguments were cut off"),
            Message::tool_result(&none, "a.txt"),
        ],
    );
    assert_eq!(
        messages(&request)[1]["content"],
        json!([
            {"type": "tool_use", "id": "toolu_1", "name": "write_file", "input": {}},
            {"type": "tool_use", "id": "toolu_2", "name": "list", "input": {}},
        ])
    );
}

#[test]
fn state_this_provider_did_not_write_is_not_sent() {
    let turn =
        Message::assistant_tool_calls("On it.", vec![ToolCall::new("call_1", "probe", "{}")]);
    let foreign = Message {
        provider_state: Some(ProviderState::new(
            ProviderKind::OpenAi,
            json!({"blocks": [{"type": "thinking", "thinking": "x", "signature": "s"}]}),
        )),
        ..turn.clone()
    };
    let unreadable = with_state(turn.clone(), json!("not a layout"));
    for message in [turn, foreign, unreadable] {
        let request = request("claude-sonnet-5-5", vec![Message::user("go"), message]);
        assert_eq!(
            messages(&request)[1]["content"],
            json!([
                {"type": "text", "text": "On it."},
                {"type": "tool_use", "id": "call_1", "name": "probe", "input": {}},
            ])
        );
        assert!(!build(&request, VENDOR).unwrap().replays_thinking());
    }
}

#[test]
fn a_stopped_turn_keeps_its_thinking_and_what_was_said() {
    // Stored after a cancel: the call never ran and was dropped, and a
    // second text block had begun.
    let stopped = with_state(
        Message::assistant("Let me look.\n\nActually, wa"),
        json!([
            {"type": "thinking", "thinking": "Plan.", "signature": "sig"},
            {"type": "text", "len": 12},
            {"type": "tool_use"},
        ]),
    );
    let request = request(
        "claude-sonnet-5-5",
        vec![Message::user("go"), stopped, Message::user("carry on")],
    );
    assert_eq!(
        messages(&request)[1]["content"],
        json!([
            {"type": "thinking", "thinking": "Plan.", "signature": "sig"},
            {"type": "text", "text": "Let me look."},
            {"type": "text", "text": "Actually, wa"},
        ])
    );
}

#[test]
fn text_that_was_masked_since_is_sent_whole_in_place_of_its_first_block() {
    let masked = with_state(
        Message::assistant_tool_calls(
            "The key is «REDACTED».\n\nDone.",
            vec![ToolCall::new("toolu_1", "probe", "{}")],
        ),
        json!([
            {"type": "thinking", "thinking": "", "signature": "sig"},
            {"type": "text", "len": 31},
            {"type": "tool_use"},
            {"type": "text", "len": 5},
        ]),
    );
    let request = request("claude-sonnet-5-5", vec![Message::user("go"), masked]);
    assert_eq!(
        messages(&request)[1]["content"],
        json!([
            {"type": "thinking", "thinking": "", "signature": "sig"},
            {"type": "text", "text": "The key is «REDACTED».\n\nDone."},
            {"type": "tool_use", "id": "toolu_1", "name": "probe", "input": {}},
        ])
    );
}

#[test]
fn turns_without_content_are_left_out_and_their_neighbours_joined() {
    let only_thought = with_state(
        Message::assistant(""),
        json!([{"type": "thinking", "thinking": "Hm.", "signature": "sig"}]),
    );
    let request = request(
        "claude-sonnet-5-5",
        vec![
            Message::user("first"),
            Message::assistant(""),
            Message::user(""),
            only_thought,
            Message::user("second"),
        ],
    );
    assert_eq!(
        messages(&request),
        json!([{"role": "user", "content": [
            {"type": "text", "text": "first"},
            {"type": "text", "text": "second"},
        ]}])
    );
}

#[test]
fn text_blocks_without_visible_text_are_left_out() {
    let call = ToolCall::new("toolu_1", "probe", "{}");
    let turn = with_state(
        Message::assistant_tool_calls("\n\n", vec![call.clone()]),
        json!([
            {"type": "thinking", "thinking": "", "signature": "sig"},
            {"type": "text", "len": 2},
            {"type": "tool_use"},
        ]),
    );
    let request = request(
        "claude-sonnet-5-5",
        vec![
            Message::user("go"),
            turn,
            Message::tool_result(&call, "fine"),
            Message::user(" \n\t"),
        ],
    );
    assert_eq!(
        messages(&request),
        json!([
            {"role": "user", "content": [{"type": "text", "text": "go"}]},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "", "signature": "sig"},
                {"type": "tool_use", "id": "toolu_1", "name": "probe", "input": {}},
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": "fine"},
            ]},
        ])
    );
}

#[test]
fn tool_ids_are_made_acceptable_and_unique() {
    // A session begun with Gemini under 3.x: the same ids in every turn.
    let first = ToolCall::new("call_0", "probe", "{}");
    let second = ToolCall::new("call_0", "probe", "{}");
    let odd = ToolCall::new("call:1/é", "probe", "{}");
    let request = request(
        "claude-haiku-4-5",
        vec![
            Message::user("go"),
            Message::assistant_tool_calls("", vec![first.clone()]),
            Message::tool_result(&first, "one"),
            Message::assistant_tool_calls("", vec![second.clone(), odd.clone()]),
            Message::tool_result(&second, "two"),
            Message::tool_result(&odd, "three"),
        ],
    );
    let sent = messages(&request);
    let ids = |message: usize, field: &str| -> Vec<String> {
        sent[message]["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|block| block[field].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(ids(1, "id"), ["call_0"]);
    assert_eq!(ids(2, "tool_use_id"), ["call_0"]);
    assert_eq!(ids(3, "id"), ["call_0_2", "call_1__"]);
    assert_eq!(ids(4, "tool_use_id"), ["call_0_2", "call_1__"]);
}

#[test]
fn a_single_question_is_not_cached() {
    let request = request(
        "claude-sonnet-5-5",
        vec![
            Message::system("Be brief."),
            Message::user("What is a monad?"),
        ],
    );
    let sent = serde_json::to_string(&build(&request, VENDOR).unwrap()).unwrap();
    assert!(!sent.contains("cache_control"), "{sent}");
}

#[test]
fn a_tool_loop_caches_its_fixed_prefix_and_the_conversation_so_far() {
    let call = ToolCall::new("toolu_1", "get_weather", r#"{"city":"Paris"}"#);
    let mut request = request(
        "claude-sonnet-5-5",
        vec![
            Message::system("You are a weather desk."),
            Message::user("Weather in Paris?"),
            thinking_turn(),
            Message::assistant_tool_calls("", vec![call.clone()]),
            Message::tool_result(&call, "18 degrees"),
        ],
    );
    request.tools = vec![weather_tool()];
    let sent = body(&request);
    let marker = json!({"type": "ephemeral"});
    assert_eq!(sent["system"][0]["cache_control"], marker);
    let last = sent["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["content"][0]["type"], "tool_result");
    assert_eq!(last["content"][0]["cache_control"], marker);
    let text = serde_json::to_string(&sent).unwrap();
    assert_eq!(text.matches("cache_control").count(), 2, "{text}");
}

#[test]
fn the_first_round_of_a_tool_loop_is_already_cached() {
    let mut request = request(
        "claude-sonnet-5-5",
        vec![Message::user("Weather in Paris?")],
    );
    request.tools = vec![
        weather_tool(),
        ToolDef::new("get_time", "Get the time", json!({"type": "object"})),
    ];
    let sent = body(&request);
    let marker = json!({"type": "ephemeral"});
    // Without a system prompt the tools are the whole fixed prefix.
    assert!(sent["tools"][0].get("cache_control").is_none());
    assert_eq!(sent["tools"][1]["cache_control"], marker);
    assert_eq!(sent["messages"][0]["content"][0]["cache_control"], marker);
}

#[test]
fn a_chat_is_cached_from_its_second_turn() {
    let request = request(
        "claude-sonnet-5-5",
        vec![
            Message::system("Be brief."),
            Message::user(vec![
                Part::Text("What is this?".into()),
                Part::Image(Image::from_bytes("image/png", b"png")),
            ]),
            Message::assistant("A cat."),
            Message::user("And its colour?"),
        ],
    );
    let sent = body(&request);
    let marker = json!({"type": "ephemeral"});
    assert_eq!(sent["system"][0]["cache_control"], marker);
    assert_eq!(sent["messages"][2]["content"][0]["cache_control"], marker);
    let text = serde_json::to_string(&sent).unwrap();
    assert_eq!(text.matches("cache_control").count(), 2, "{text}");
}
