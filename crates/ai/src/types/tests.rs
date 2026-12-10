use serde_json::{Value, json};

use super::*;

fn load(json: &str) -> Message {
    serde_json::from_str(json).expect("message parses")
}

fn save(message: &Message) -> String {
    serde_json::to_string(message).expect("message serialises")
}

/// Three history lines as 3.3 wrote them.
const RUNNER_LINES: [&str; 3] = [
    r#"{"role":"assistant","content":"optional narration","tool_calls":[{"id":"call_abc","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"a.go\"}"}}]}"#,
    r#"{"role":"tool","content":"File: /abs/a.go\n\n...","name":"read_file","tool_call_id":"call_abc"}"#,
    r#"{"role":"assistant","content":"final answer"}"#,
];

#[test]
fn runner_history_lines_round_trip_byte_for_byte() {
    let messages: Vec<Message> = RUNNER_LINES.iter().map(|line| load(line)).collect();

    let call = ToolCall::new("call_abc", "read_file", r#"{"path":"a.go"}"#);
    assert_eq!(
        messages,
        [
            Message::assistant_tool_calls("optional narration", vec![call.clone()]),
            Message::tool_result(&call, "File: /abs/a.go\n\n..."),
            Message::assistant("final answer"),
        ]
    );
    for (message, line) in messages.iter().zip(RUNNER_LINES) {
        assert_eq!(save(message), line);
    }
}

/// Session documents as 3.3 wrote them.
const CHAT_SESSION: &str = r#"{
  "kind": "chat",
  "name": "chat-one",
  "updated_at": "2026-07-07T09:15:02.123456Z",
  "chat": {
    "transcript": [
      { "role": "user", "content": "hello", "timestamp": "11:15" },
      { "role": "assistant", "content": "Hi! How can I help?", "timestamp": "11:15" }
    ],
    "history": [
      { "role": "system", "content": "You are GPTerminal, ..." },
      { "role": "user", "content": "hello" },
      { "role": "assistant", "tool_calls": [
          { "id": "call_1", "type": "function", "function": { "name": "list_directory", "arguments": "{\"path\":\".\"}" } } ] },
      { "role": "tool", "content": "a.txt", "tool_call_id": "call_1" },
      { "role": "assistant", "content": "Hi! How can I help?" }
    ]
  }
}"#;

const SERVE_SESSION: &str = r#"{ "kind": "code", "name": "gui-1", "updated_at": "2026-07-07T09:15:02Z",
  "chat": { "transcript": null, "history": [ { "role": "system", "content": "..." }, { "role": "user", "content": "fix the build" } ] } }"#;

const GPTDO_SESSION: &str = r#"{
  "kind": "gptdo",
  "name": "do1",
  "updated_at": "2026-07-06T10:00:00Z",
  "gptdo": {
    "request": "create a file",
    "messages": [ { "role": "system", "content": "..." }, { "role": "user", "content": "create a file" } ],
    "cwd": "/home/alice/proj",
    "auto_approve": false,
    "completed": true,
    "summary": "done"
  }
}"#;

const AGENT_SESSION: &str = r#"{
  "kind": "agent",
  "name": "ag1",
  "updated_at": "2026-07-05T10:00:00Z",
  "agent": {
    "objective": "refactor x",
    "messages": [ { "role": "system", "content": "..." }, { "role": "user", "content": "refactor x" } ],
    "cwd": "/home/alice/proj",
    "auto_approve": true,
    "completed": false,
    "summary": "",
    "step_count": 3
  }
}"#;

#[test]
fn the_histories_of_every_3x_session_kind_round_trip() {
    let samples = [
        (CHAT_SESSION, "/chat/history", 5),
        (SERVE_SESSION, "/chat/history", 2),
        (GPTDO_SESSION, "/gptdo/messages", 2),
        (AGENT_SESSION, "/agent/messages", 2),
    ];
    for (document, pointer, count) in samples {
        let document: Value = serde_json::from_str(document).unwrap();
        let stored = document.pointer(pointer).expect("history is present");
        let messages: Vec<Message> = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(messages.len(), count, "{pointer}");
        assert_eq!(
            &serde_json::to_value(&messages).unwrap(),
            stored,
            "{pointer}"
        );
    }
}

#[test]
fn a_chat_history_loads_into_the_neutral_model() {
    let document: Value = serde_json::from_str(CHAT_SESSION).unwrap();
    let messages: Vec<Message> =
        serde_json::from_value(document["chat"]["history"].clone()).unwrap();

    assert_eq!(messages[0], Message::system("You are GPTerminal, ..."));
    assert_eq!(messages[1], Message::user("hello"));

    let asks = &messages[2];
    assert_eq!(asks.role, MessageRole::Assistant);
    assert!(asks.content.is_empty());
    assert_eq!(
        asks.tool_calls,
        [ToolCall::new("call_1", "list_directory", r#"{"path":"."}"#)]
    );

    // 3.3 did not always store the tool name; the id is what links the result.
    let result = &messages[3];
    assert_eq!(result.role, MessageRole::Tool);
    assert_eq!(result.text(), "a.txt");
    assert_eq!(result.tool_call_id.as_deref(), Some("call_1"));
    assert_eq!(result.name, None);
}

#[test]
fn a_vision_message_round_trips_with_its_image() {
    let stored = r#"{"role":"user","content":[{"type":"text","text":"q"},{"type":"image_url","image_url":{"url":"data:image/png;base64,AAAA","detail":"auto"}}]}"#;
    let message = load(stored);

    assert_eq!(
        message.content,
        Content::Parts(vec![
            Part::Text("q".into()),
            Part::Image(Image {
                source: ImageSource::Base64 {
                    media_type: "image/png".into(),
                    data: "AAAA".into(),
                },
                detail: Some("auto".into()),
            }),
        ])
    );
    assert_eq!(message.text(), "q");
    assert_eq!(message.content.images().count(), 1);
    assert_eq!(save(&message), stored);

    // The same message built in code, as `read` does for an image file.
    let mut image = Image::from_bytes("image/png", &[0, 0, 0]);
    image.detail = Some("auto".into());
    let built = Message::user(vec![Part::Text("q".into()), Part::Image(image)]);
    assert_eq!(built, message);
}

#[test]
fn image_addresses_that_are_not_inline_data_are_kept_as_written() {
    for url in [
        "https://example.com/cat.png",
        "data:text/plain,not%20base64",
        "data:image/png;base64",
    ] {
        let stored = json!({"role": "user", "content": [
            {"type": "image_url", "image_url": {"url": url}}
        ]});
        let message: Message = serde_json::from_value(stored.clone()).unwrap();
        let image = message.content.images().next().unwrap();
        assert_eq!(image.source, ImageSource::Url(url.to_owned()));
        assert_eq!(image.detail, None);
        assert_eq!(serde_json::to_value(&message).unwrap(), stored);
    }
}

#[test]
fn an_image_built_from_bytes_becomes_a_data_url() {
    let image = Image::from_bytes("image/jpeg", &[0xff, 0xd8, 0xff]);
    assert_eq!(
        image.source,
        ImageSource::Base64 {
            media_type: "image/jpeg".into(),
            data: "/9j/".into(),
        }
    );
    assert_eq!(image.url(), "data:image/jpeg;base64,/9j/");
    assert_eq!(Image::from_url(image.url()), image);

    // Parameters of the media type survive the trip through the URL form.
    let with_parameter = Image::from_url("data:image/svg+xml;charset=utf-8;base64,PHN2Zz4=");
    assert_eq!(
        with_parameter.url(),
        "data:image/svg+xml;charset=utf-8;base64,PHN2Zz4="
    );
}

#[test]
fn truncated_arguments_are_kept_verbatim() {
    let stored = r#"{"role":"assistant","tool_calls":[{"id":"call_9","type":"function","function":{"name":"write_file","arguments":"{\"path\":\"a.txt\",\"content\":\"unfinis"}}]}"#;
    let message = load(stored);
    let call = &message.tool_calls[0];

    assert_eq!(call.arguments, r#"{"path":"a.txt","content":"unfinis"#);
    assert!(call.parsed_arguments().is_err());
    assert_eq!(save(&message), stored);
}

#[test]
fn a_call_stored_without_arguments_reads_as_an_empty_object() {
    // go-openai dropped an empty `arguments` string from the file.
    let stored = r#"{"role":"assistant","tool_calls":[{"id":"call_2","type":"function","function":{"name":"list_directory"}}]}"#;
    let message = load(stored);
    let call = &message.tool_calls[0];

    assert_eq!(call.arguments, "");
    assert_eq!(call.parsed_arguments().unwrap(), json!({}));
    assert_eq!(save(&message), stored);

    let spaced = ToolCall::new("c", "list_directory", " \n");
    assert_eq!(spaced.parsed_arguments().unwrap(), json!({}));
    let real = ToolCall::new("c", "read_file", r#"{"path":"a","limit":3}"#);
    assert_eq!(
        real.parsed_arguments().unwrap(),
        json!({"path": "a", "limit": 3})
    );
}

#[test]
fn the_reader_accepts_everything_a_3x_file_can_hold() {
    let message = load(
        r#"{
            "role": "assistant",
            "content": null,
            "refusal": "no",
            "reasoning_content": "thought",
            "function_call": {"name": "old", "arguments": "{}"},
            "name": null,
            "tool_calls": [
                {"index": 0, "id": "call_1", "type": "function", "function": {"name": "glob", "arguments": "{}"}},
                {"index": 1, "type": "function", "function": {}}
            ],
            "tool_call_id": "",
            "some_future_key": [1, 2, 3]
        }"#,
    );
    assert_eq!(message.role, MessageRole::Assistant);
    assert!(message.content.is_empty());
    assert_eq!(message.name, None);
    assert_eq!(message.tool_call_id, None);
    assert_eq!(
        message.tool_calls,
        [
            ToolCall::new("call_1", "glob", "{}"),
            ToolCall::new("", "", "")
        ]
    );

    assert!(load(r#"{"role":"user"}"#).content.is_empty());
    assert!(
        load(r#"{"role":"assistant","tool_calls":null}"#)
            .tool_calls
            .is_empty()
    );
}

#[test]
fn an_empty_assistant_turn_is_written_with_empty_content() {
    // What 3.3 stored for such a turn loads...
    let message = load(r#"{"role":"assistant"}"#);
    assert_eq!(message, Message::assistant(""));
    // ...and is written back in a form servers accept on replay.
    assert_eq!(save(&message), r#"{"role":"assistant","content":""}"#);

    // Content stays absent where 3.3 left it out and the message is valid
    // without it.
    let call = ToolCall::new("call_1", "glob", "{}");
    assert_eq!(
        save(&Message::assistant_tool_calls("", vec![call])),
        r#"{"role":"assistant","tool_calls":[{"id":"call_1","type":"function","function":{"name":"glob","arguments":"{}"}}]}"#
    );
    assert_eq!(save(&Message::user("")), r#"{"role":"user"}"#);
}

#[test]
fn provider_state_is_stored_tagged_and_only_given_to_its_provider() {
    let thinking = json!({"thinking": [{"type": "thinking", "thinking": "", "signature": "EqQB"}]});
    let mut message = Message::assistant("Let me check.");
    message.provider_state = Some(ProviderState::new(
        ProviderKind::Anthropic,
        thinking.clone(),
    ));

    let stored = serde_json::to_value(&message).unwrap();
    assert_eq!(
        stored,
        json!({
            "role": "assistant",
            "content": "Let me check.",
            "provider_state": {"provider": "anthropic", "data": thinking}
        })
    );

    let loaded: Message = serde_json::from_value(stored).unwrap();
    assert_eq!(loaded, message);
    assert_eq!(loaded.state_for(ProviderKind::Anthropic), Some(&thinking));
    for other in [
        ProviderKind::OpenAi,
        ProviderKind::Gemini,
        ProviderKind::OpenClaw,
    ] {
        assert_eq!(loaded.state_for(other), None, "{other}");
    }
    assert_eq!(
        loaded.provider_state.as_ref().map(ProviderState::provider),
        Some(ProviderKind::Anthropic)
    );
}

#[test]
fn state_from_an_unknown_provider_is_dropped_and_the_message_kept() {
    for state in [
        json!({"provider": "mistral", "data": {"x": 1}}),
        json!({"provider": "anthropic"}),
        json!("garbage"),
        json!(null),
    ] {
        let stored = json!({"role": "assistant", "content": "hi", "provider_state": state});
        let message: Message = serde_json::from_value(stored).unwrap();
        assert_eq!(message, Message::assistant("hi"));
    }
}

#[test]
fn files_this_version_cannot_represent_are_refused() {
    let unknown_role = serde_json::from_str::<Message>(r#"{"role":"narrator","content":"x"}"#);
    assert!(
        unknown_role
            .unwrap_err()
            .to_string()
            .contains("unknown variant `narrator`")
    );

    let unknown_part = serde_json::from_str::<Message>(
        r#"{"role":"user","content":[{"type":"input_audio","input_audio":{}}]}"#,
    );
    assert!(
        unknown_part
            .unwrap_err()
            .to_string()
            .contains("unsupported content part type `input_audio`")
    );

    let image_without_url =
        serde_json::from_str::<Message>(r#"{"role":"user","content":[{"type":"image_url"}]}"#);
    assert!(
        image_without_url
            .unwrap_err()
            .to_string()
            .contains("missing field `image_url`")
    );
}

#[test]
fn text_joins_the_text_parts_and_skips_images() {
    let content = Content::Parts(vec![
        Part::Text("first".into()),
        Part::Image(Image::from_url("https://example.com/a.png")),
        Part::Text("second".into()),
    ]);
    assert_eq!(content.text(), "first\nsecond");
    assert!(!content.is_empty());

    let only_image = Content::Parts(vec![Part::Image(Image::from_bytes("image/png", b"x"))]);
    assert_eq!(only_image.text(), "");
    assert!(!only_image.is_empty());

    assert!(Content::Parts(vec![Part::Text(String::new())]).is_empty());
    assert!(Content::Parts(Vec::new()).is_empty());
    assert_eq!(Content::from("plain").images().count(), 0);
}

#[test]
fn the_system_text_of_a_request_gathers_every_system_message() {
    let mut request = ChatRequest::new(
        "claude-sonnet-5-5",
        vec![
            Message::system("You are GPTerminal."),
            Message::user("hi"),
            Message::system(""),
            Message::assistant("hello"),
            Message::system("Answer in French."),
        ],
    );
    assert_eq!(
        request.system_text().as_deref(),
        Some("You are GPTerminal.\n\nAnswer in French.")
    );

    request
        .messages
        .retain(|message| message.role != MessageRole::System);
    assert_eq!(request.system_text(), None);
}

#[test]
fn a_new_request_asks_for_nothing_optional() {
    let request = ChatRequest::new("gpt-6.2-sol", vec![Message::user("hi")]);
    assert_eq!(request.temperature, None);
    assert_eq!(request.max_tokens, None);
    assert_eq!(request.effort, Effort::None);
    assert!(request.tools.is_empty());
    assert!(!request.json);
}

#[test]
fn usage_reports_merge_into_the_largest_running_totals() {
    // Anthropic: `message_start` has the input classes and a first output
    // count, `message_delta` the growing output count.
    let mut usage = Usage {
        input: 472,
        cached_input: 1000,
        cache_write: 200,
        output: 2,
        reasoning: 0,
    };
    usage.merge(Usage {
        output: 89,
        reasoning: 40,
        ..Usage::default()
    });
    assert_eq!(
        usage,
        Usage {
            input: 472,
            cached_input: 1000,
            cache_write: 200,
            output: 89,
            reasoning: 40,
        }
    );
    assert_eq!(usage.prompt_tokens(), 1672);
    assert_eq!(usage.total(), 1761);

    // The tracker's classes; reasoning is already inside `output`.
    assert_eq!(
        TokenUsage::from(usage),
        TokenUsage {
            input: 472,
            cached_input: 1000,
            cache_write: 200,
            output: 89,
        }
    );
}

#[test]
fn stop_reasons_have_stable_names_and_a_notice_when_abnormal() {
    let expected = [
        (StopReason::End, "end", None),
        (StopReason::ToolUse, "tool_use", None),
        (
            StopReason::MaxTokens,
            "max_tokens",
            Some("output cut at the token limit"),
        ),
        (
            StopReason::Refusal,
            "refusal",
            Some("the model declined to answer"),
        ),
        (
            StopReason::Filtered,
            "filtered",
            Some("the provider's content filter stopped the answer"),
        ),
        (StopReason::Other, "other", Some("the model stopped early")),
    ];
    for (reason, name, notice) in expected {
        assert_eq!(reason.as_str(), name);
        assert_eq!(reason.to_string(), name);
        assert_eq!(serde_json::to_value(reason).unwrap(), json!(name));
        assert_eq!(
            serde_json::from_value::<StopReason>(json!(name)).unwrap(),
            reason
        );
        assert_eq!(reason.notice(), notice);
    }
}

#[test]
fn roles_use_the_stored_names() {
    for (role, name) in [
        (MessageRole::System, "system"),
        (MessageRole::User, "user"),
        (MessageRole::Assistant, "assistant"),
        (MessageRole::Tool, "tool"),
    ] {
        assert_eq!(role.as_str(), name);
        assert_eq!(serde_json::to_value(role).unwrap(), json!(name));
    }
}

#[test]
fn a_failed_tool_result_says_so_and_a_successful_one_stores_nothing_new() {
    let call = ToolCall::new("call_1", "run_command", r#"{"command":"false"}"#);
    let failed = Message::tool_error(&call, "exit status 1");
    assert!(failed.is_error);
    assert_eq!(
        serde_json::to_value(&failed).unwrap(),
        json!({
            "role": "tool",
            "content": "exit status 1",
            "name": "run_command",
            "tool_call_id": "call_1",
            "is_error": true
        })
    );
    assert_eq!(
        serde_json::from_value::<Message>(serde_json::to_value(&failed).unwrap()).unwrap(),
        failed
    );

    // The 3.x shape, byte for byte, and what 3.x wrote reads as a success.
    let succeeded = Message::tool_result(&call, "ok");
    assert!(!succeeded.is_error);
    assert_eq!(
        serde_json::to_string(&succeeded).unwrap(),
        r#"{"role":"tool","content":"ok","name":"run_command","tool_call_id":"call_1"}"#
    );
    let stored: Message =
        serde_json::from_str(r#"{"role":"tool","content":"ok","tool_call_id":"call_1"}"#).unwrap();
    assert!(!stored.is_error);
    let stored: Message =
        serde_json::from_str(r#"{"role":"tool","content":"x","is_error":null}"#).unwrap();
    assert!(!stored.is_error);
}

#[test]
fn a_full_context_window_is_its_own_stop_reason() {
    assert_eq!(StopReason::ContextWindow.as_str(), "context_window");
    assert_eq!(
        serde_json::to_string(&StopReason::ContextWindow).unwrap(),
        r#""context_window""#
    );
    assert_eq!(
        StopReason::ContextWindow.notice(),
        Some("the conversation no longer fits the model's context window")
    );
    assert_eq!(
        StopReason::MaxTokens.notice(),
        Some("output cut at the token limit")
    );
}

#[test]
fn a_request_belongs_to_no_conversation_unless_the_caller_names_one() {
    let mut request = ChatRequest::new("m", vec![Message::user("hi")]);
    assert_eq!(request.session, None);
    request.session = Some("0193c2f1-chat".to_owned());
    assert_eq!(request.clone().session.as_deref(), Some("0193c2f1-chat"));
}
