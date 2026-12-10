use gpterminal_core::settings::Effort;

use super::*;
use crate::provider::ToolCallDelta;
use crate::types::{Image, Part, StopReason, ToolCall, ToolDef, Usage};

const ROUTE: &str = "/v1/chat/completions";

/// The streaming example of the Chat Completions reference.
const HELLO: &str = concat!(
    r#"data: {"id":"chatcmpl-123","object":"chat.completion.chunk","created":1694268190,"model":"gpt-6.2-astra", "system_fingerprint": "fp_44709d6fcb", "choices":[{"index":0,"delta":{"role":"assistant","content":""},"logprobs":null,"finish_reason":null}]}"#,
    "\n\n",
    r#"data: {"id":"chatcmpl-123","object":"chat.completion.chunk","created":1694268190,"model":"gpt-6.2-astra", "system_fingerprint": "fp_44709d6fcb", "choices":[{"index":0,"delta":{"content":"Hello"},"logprobs":null,"finish_reason":null}]}"#,
    "\n\n",
    r#"data: {"id":"chatcmpl-123","object":"chat.completion.chunk","created":1694268190,"model":"gpt-6.2-astra", "system_fingerprint": "fp_44709d6fcb", "choices":[{"index":0,"delta":{},"logprobs":null,"finish_reason":"stop"}]}"#,
    "\n\n",
    "data: [DONE]\n\n",
);

/// A tool call in fragments, then the usage chunk `include_usage` adds.
const TOOL_CALL: &str = concat!(
    r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_abc123","type":"function","function":{"name":"run_command","arguments":""}}]},"finish_reason":null}]}"#,
    "\n\n",
    r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"comm"}}]},"finish_reason":null}]}"#,
    "\n\n",
    r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"and\":\"ls\"}"}}]},"finish_reason":null}]}"#,
    "\n\n",
    r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
    "\n\n",
    r#"data: {"choices":[],"usage":{"prompt_tokens":82,"completion_tokens":17,"total_tokens":99}}"#,
    "\n\n",
    "data: [DONE]\n\n",
);

fn compatible(server: &MockServer) -> OpenAi {
    provider(&server.uri(), Api::Chat, false)
}

fn own(server: &MockServer) -> OpenAi {
    provider(&server.uri(), Api::Chat, true)
}

fn run_command() -> ToolDef {
    ToolDef::new(
        "run_command",
        "Run a shell command",
        json!({"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]}),
    )
}

fn one_chunk(delta: Value, finish_reason: &str) -> String {
    let chunk = json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}]});
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

#[tokio::test]
async fn a_conversation_is_sent_in_the_chat_completions_shape() {
    let server = serve(ROUTE, event_stream(HELLO)).await;
    let call = ToolCall::new("call_1", "read_file", r#"{"path":"a"}"#);
    let mut request = ChatRequest::new(
        "llama3.2",
        vec![
            Message::system("SYS"),
            Message::user(vec![
                Part::Text("What does this screenshot show?".to_owned()),
                Part::Image(Image::from_bytes("image/png", &[0, 0, 0])),
            ]),
            Message::assistant_tool_calls("", vec![call.clone()]),
            Message::tool_result(&call, "File: a"),
            Message::assistant(""),
            Message::user("and now?"),
        ],
    );
    request.tools = vec![run_command()];
    request.temperature = Some(0.0);
    request.max_tokens = Some(900);

    turn(&compatible(&server), &request).await;

    assert_eq!(
        sent(&server).await,
        json!({
            "model": "llama3.2",
            "messages": [
                {"role": "system", "content": "SYS"},
                {"role": "user", "content": [
                    {"type": "text", "text": "What does this screenshot show?"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA", "detail": "auto"}}
                ]},
                {"role": "assistant", "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"a\"}"}}
                ]},
                {"role": "tool", "tool_call_id": "call_1", "content": "File: a"},
                {"role": "assistant", "content": ""},
                {"role": "user", "content": "and now?"}
            ],
            "stream": true,
            "stream_options": {"include_usage": true},
            "max_tokens": 900,
            "temperature": 0.0,
            "tools": [{
                "type": "function",
                "function": {
                    "name": "run_command",
                    "description": "Run a shell command",
                    "parameters": {"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]}
                }
            }]
        })
    );
}

#[tokio::test]
async fn a_compatible_server_gets_effort_and_json_mode_in_the_common_form() {
    let server = serve(ROUTE, event_stream(HELLO)).await;
    let mut request = ChatRequest::new("qwen3", vec![Message::user("Reply in JSON.")]);
    request.effort = Effort::Max;
    request.json = true;

    turn(&compatible(&server), &request).await;

    let body = sent(&server).await;
    assert_eq!(body["reasoning_effort"], "high");
    assert_eq!(body["response_format"], json!({"type": "json_object"}));
    for absent in [
        "store",
        "max_tokens",
        "max_completion_tokens",
        "temperature",
        "tools",
    ] {
        assert_eq!(body.get(absent), None, "{absent}");
    }
}

#[tokio::test]
async fn json_mode_is_not_asked_for_when_the_conversation_never_says_json() {
    let server = serve(ROUTE, event_stream(HELLO)).await;
    let mut request = hello("gpt-4o-mini");
    request.json = true;

    turn(&own(&server), &request).await;

    assert_eq!(sent(&server).await.get("response_format"), None);
}

#[tokio::test]
async fn openai_s_own_models_are_sent_what_their_family_accepts() {
    let server = serve(ROUTE, event_stream(HELLO)).await;
    let provider = own(&server);
    let mut reasoning = ChatRequest::new(
        "gpt-6-luna",
        vec![Message::system("SYS"), Message::user("Hello")],
    );
    reasoning.effort = Effort::Max;
    reasoning.temperature = Some(0.7);
    reasoning.max_tokens = Some(2_000);
    let mut legacy = reasoning.clone();
    legacy.model = "gpt-4o-mini".to_owned();
    let mut quiet = reasoning.clone();
    quiet.model = "gpt-5.4".to_owned();
    quiet.effort = Effort::None;

    for request in [&reasoning, &legacy, &quiet] {
        turn(&provider, request).await;
    }

    let bodies = bodies(&server).await;
    // A reasoning model: the developer role, no sampling, room for the
    // reasoning on top of the visible budget.
    assert_eq!(
        bodies[0]["messages"][0],
        json!({"role": "developer", "content": "SYS"})
    );
    assert_eq!(bodies[0]["reasoning_effort"], "max");
    assert_eq!(bodies[0].get("temperature"), None);
    assert_eq!(bodies[0]["max_completion_tokens"], 102_000);
    assert_eq!(bodies[0].get("max_tokens"), None);
    assert_eq!(bodies[0]["store"], false);
    assert_eq!(
        bodies[0]["stream_options"],
        json!({"include_usage": true, "include_obfuscation": false})
    );
    // The GPT-4 generation: no effort parameter, sampling as configured.
    assert_eq!(
        bodies[1]["messages"][0],
        json!({"role": "system", "content": "SYS"})
    );
    assert_eq!(bodies[1].get("reasoning_effort"), None);
    assert_eq!(bodies[1]["temperature"], 0.7);
    assert_eq!(bodies[1]["max_completion_tokens"], 2_000);
    // GPT-5.4 does not reason unless asked to, and then takes a temperature.
    assert_eq!(bodies[2].get("reasoning_effort"), None);
    assert_eq!(bodies[2]["temperature"], 0.7);
    assert_eq!(bodies[2]["max_completion_tokens"], 2_000);
}

#[tokio::test]
async fn an_openai_reasoning_model_behind_a_gateway_is_still_sent_what_it_accepts() {
    let server = serve(ROUTE, event_stream(HELLO)).await;
    let gateway = compatible(&server);
    // What a 3.x configuration holds.
    let mut first = ChatRequest::new("o3", vec![Message::system("SYS"), Message::user("Hello")]);
    first.temperature = Some(0.7);
    first.max_tokens = Some(8_192);
    let mut newer = first.clone();
    newer.model = "gpt-5.2".to_owned();
    newer.effort = Effort::Max;
    // No early refusal here: what a gateway does with tools is its own
    // business.
    let mut with_tools = first.clone();
    with_tools.model = "gpt-5.4".to_owned();
    with_tools.effort = Effort::Low;
    with_tools.tools = vec![run_command()];
    let mut unknown = first.clone();
    unknown.model = "llama3.2".to_owned();

    for request in [&first, &newer, &with_tools, &unknown] {
        turn(&gateway, request).await;
    }

    let bodies = bodies(&server).await;
    // `max_tokens` is "not compatible with o-series models", and the cap
    // that replaces it counts the hidden reasoning.
    assert_eq!(bodies[0]["max_completion_tokens"], 33_192);
    assert_eq!(bodies[0].get("max_tokens"), None);
    assert_eq!(bodies[0].get("temperature"), None);
    assert_eq!(bodies[0].get("reasoning_effort"), None);
    assert_eq!(
        bodies[0]["messages"][0],
        json!({"role": "system", "content": "SYS"})
    );
    // What is OpenAI's own stays with OpenAI's endpoint.
    assert_eq!(bodies[0].get("store"), None);
    assert_eq!(bodies[0]["stream_options"], json!({"include_usage": true}));

    assert_eq!(bodies[1]["reasoning_effort"], "xhigh");
    assert_eq!(bodies[1]["max_completion_tokens"], 108_192);
    assert_eq!(bodies[1].get("temperature"), None);

    assert_eq!(bodies[2]["reasoning_effort"], "low");
    assert_eq!(bodies[2]["tools"][0]["function"]["name"], "run_command");

    assert_eq!(bodies[3]["max_tokens"], 8_192);
    assert_eq!(bodies[3]["temperature"], 0.7);
    assert_eq!(bodies[3].get("max_completion_tokens"), None);
}

#[tokio::test]
async fn tools_over_chat_completions_follow_the_rules_of_the_model() {
    let server = serve(ROUTE, event_stream(HELLO)).await;
    let provider = own(&server);
    let mut request = hello("gpt-6-luna");
    request.tools = vec![run_command()];
    request.max_tokens = Some(2_000);

    // Functions only at effort `none`, which is sent for the user.
    turn(&provider, &request).await;
    let body = sent(&server).await;
    assert_eq!(body["reasoning_effort"], "none");
    assert_eq!(body["max_completion_tokens"], 2_000);

    request.effort = Effort::High;
    let (_, error) = events(&provider, &request).await;
    let error = error.unwrap();
    assert_eq!(
        error.to_string(),
        "tool calling with gpt-6-luna at effort high over Chat Completions is not supported with openai"
    );
    assert_eq!(
        error.hint().as_deref(),
        Some("run `gpterminal config set openai_api auto` to use the Responses API")
    );

    request.model = "gpt-6.2-sol".to_owned();
    request.effort = Effort::None;
    let (_, error) = events(&provider, &request).await;
    assert_eq!(
        error.unwrap().to_string(),
        "tool calling with gpt-6.2-sol over Chat Completions is not supported with openai"
    );
    assert_eq!(
        bodies(&server).await.len(),
        1,
        "a request that can only be rejected is not sent"
    );
}

#[tokio::test]
async fn the_reference_text_stream_becomes_text_and_a_stop() {
    let server = serve(ROUTE, event_stream(HELLO)).await;

    let (events, error) = events(&compatible(&server), &hello("llama3.2")).await;

    assert_eq!(error, None);
    assert_eq!(
        events,
        [
            StreamEvent::Text("Hello".to_owned()),
            StreamEvent::stop(StopReason::End)
        ]
    );
}

#[tokio::test]
async fn tool_call_fragments_are_passed_on_with_their_index() {
    let server = serve(ROUTE, event_stream(TOOL_CALL)).await;
    let provider = compatible(&server);

    let (events, error) = events(&provider, &hello("llama3.2")).await;

    assert_eq!(error, None);
    assert_eq!(
        events,
        [
            StreamEvent::ToolCall(ToolCallDelta {
                index: Some(0),
                id: Some("call_abc123".to_owned()),
                name: Some("run_command".to_owned()),
                arguments: String::new(),
            }),
            StreamEvent::ToolCall(ToolCallDelta {
                index: Some(0),
                arguments: "{\"comm".to_owned(),
                ..ToolCallDelta::default()
            }),
            StreamEvent::ToolCall(ToolCallDelta {
                index: Some(0),
                arguments: "and\":\"ls\"}".to_owned(),
                ..ToolCallDelta::default()
            }),
            StreamEvent::Usage(Usage {
                input: 82,
                output: 17,
                ..Usage::default()
            }),
            StreamEvent::stop(StopReason::ToolUse),
        ]
    );

    let turn = turn(&provider, &hello("llama3.2")).await;
    assert_eq!(
        turn.tool_calls,
        [ToolCall::new(
            "call_abc123",
            "run_command",
            r#"{"command":"ls"}"#
        )]
    );
    assert_eq!(turn.stop, Some(StopReason::ToolUse));
}

#[tokio::test]
async fn calls_without_an_index_stay_separate_calls() {
    let body = concat!(
        r#"data: {"choices":[{"delta":{"tool_calls":[{"id":"call_a","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"a\"}"}}]}}]}"#,
        "\n\n",
        r#"data: {"choices":[{"delta":{"tool_calls":[{"id":"call_b","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"b\"}"}}]}}]}"#,
        "\n\n",
        r#"data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        "\n\n",
        "data: [DONE]\n\n",
    );
    let server = serve(ROUTE, event_stream(body)).await;

    let turn = turn(&compatible(&server), &hello("llama3.2")).await;

    assert_eq!(
        turn.tool_calls,
        [
            ToolCall::new("call_a", "read_file", r#"{"path":"a"}"#),
            ToolCall::new("call_b", "read_file", r#"{"path":"b"}"#),
        ]
    );
}

#[tokio::test]
async fn usage_is_split_into_the_classes_that_are_billed_apart() {
    let body = concat!(
        r#"data: {"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":null}"#,
        "\n\n",
        r#"data: {"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":300,"total_tokens":1300,"prompt_tokens_details":{"cached_tokens":600,"cache_write_tokens":150,"audio_tokens":0},"completion_tokens_details":{"reasoning_tokens":120,"audio_tokens":0}}}"#,
        "\n\n",
        "data: [DONE]\n\n",
    );
    let server = serve(ROUTE, event_stream(body)).await;

    let turn = turn(&own(&server), &hello("gpt-5.4")).await;

    assert_eq!(
        turn.usage,
        Some(Usage {
            input: 250,
            cached_input: 600,
            cache_write: 150,
            output: 300,
            reasoning: 120,
        })
    );
}

#[tokio::test]
async fn counts_that_come_before_the_answer_are_held_back_until_it_starts() {
    let role = r#"data: {"choices":[{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":null}],"usage":{"prompt_tokens":5,"completion_tokens":0,"total_tokens":5}}"#;
    let text = r#"data: {"choices":[{"index":0,"delta":{"content":"Hi"},"finish_reason":null}],"usage":{"prompt_tokens":5,"completion_tokens":1,"total_tokens":6}}"#;
    let finish = r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}"#;
    let counts = |output| {
        StreamEvent::Usage(Usage {
            input: 5,
            output,
            ..Usage::default()
        })
    };

    // A server that reports the counts with every chunk.
    let whole = format!("{role}\n\n{text}\n\n{finish}\n\ndata: [DONE]\n\n");
    let server = serve(ROUTE, event_stream(whole)).await;
    let (events, error) = events(&compatible(&server), &hello("qwen3")).await;
    assert_eq!(error, None);
    assert_eq!(
        events,
        [
            StreamEvent::Text("Hi".to_owned()),
            counts(0),
            counts(1),
            counts(2),
            StreamEvent::stop(StopReason::End),
        ]
    );

    // The connection is lost after the first chunk: nothing of the answer
    // arrived, so nothing is emitted and the request may be sent again.
    let server = serve(ROUTE, event_stream(format!("{role}\n\n"))).await;
    let (events, error) = self::events(&compatible(&server), &hello("qwen3")).await;
    assert_eq!((events, error), (vec![], None));

    // An answer without text still reports what it cost, before it stops.
    let server = serve(
        ROUTE,
        event_stream(format!("{role}\n\n{finish}\n\ndata: [DONE]\n\n")),
    )
    .await;
    let (events, _) = self::events(&compatible(&server), &hello("qwen3")).await;
    assert_eq!(events, [counts(2), StreamEvent::stop(StopReason::End)]);
}

#[tokio::test]
async fn every_finish_reason_reaches_the_caller() {
    let cases = [
        ("stop", StopReason::End, None),
        ("length", StopReason::MaxTokens, None),
        ("content_filter", StopReason::Filtered, None),
        ("tool_calls", StopReason::ToolUse, None),
        ("function_call", StopReason::ToolUse, None),
        (
            "insufficient_system_resource",
            StopReason::Other,
            Some("insufficient_system_resource"),
        ),
    ];
    for (finish_reason, reason, detail) in cases {
        let server = serve(
            ROUTE,
            event_stream(one_chunk(json!({"content": "partial"}), finish_reason)),
        )
        .await;

        let (events, error) = events(&compatible(&server), &hello("llama3.2")).await;

        assert_eq!(error, None);
        assert_eq!(
            events.last(),
            Some(&StreamEvent::Stop {
                reason,
                detail: detail.map(str::to_owned)
            }),
            "{finish_reason}"
        );
    }
}

#[tokio::test]
async fn a_refusal_is_a_stop_reason_with_the_model_s_words() {
    let server = serve(
        ROUTE,
        event_stream(one_chunk(
            json!({"content": null, "refusal": "I can't help with that."}),
            "stop",
        )),
    )
    .await;

    let (events, _) = events(&own(&server), &hello("gpt-4o-mini")).await;

    assert_eq!(
        events,
        [StreamEvent::Stop {
            reason: StopReason::Refusal,
            detail: Some("I can't help with that.".to_owned())
        }]
    );
}

#[tokio::test]
async fn thinking_of_compatible_servers_is_shown_as_reasoning() {
    let body = concat!(
        r#"data: {"choices":[{"index":0,"delta":{"reasoning_content":"Let me think. "}}]}"#,
        "\n\n",
        r#"data: {"choices":[{"index":0,"delta":{"reasoning":"Carefully."}}]}"#,
        "\n\n",
        r#"data: {"choices":[{"index":0,"delta":{"content":"42"},"finish_reason":"stop"}]}"#,
        "\n\n",
        "data: [DONE]\n\n",
    );
    let server = serve(ROUTE, event_stream(body)).await;

    let turn = turn(&compatible(&server), &hello("deepseek-r1")).await;

    assert_eq!(turn.reasoning, "Let me think. Carefully.");
    assert_eq!(turn.text, "42");
}

#[tokio::test]
async fn a_server_that_closes_without_done_still_ends_a_finished_answer() {
    let finished =
        r#"data: {"choices":[{"index":0,"delta":{"content":"done"},"finish_reason":"stop"}]}"#;
    let server = serve(ROUTE, event_stream(format!("{finished}\n\n"))).await;
    let turn = turn(&compatible(&server), &hello("llama3.2")).await;
    assert_eq!(turn.stop, Some(StopReason::End));

    // No finish reason and no end marker: the connection was lost.
    let cut =
        r#"data: {"choices":[{"index":0,"delta":{"content":"half an ans"},"finish_reason":null}]}"#;
    let server = serve(ROUTE, event_stream(format!("{cut}\n\n"))).await;
    let (events, error) = events(&compatible(&server), &hello("llama3.2")).await;
    assert_eq!(error, None);
    assert_eq!(events, [StreamEvent::Text("half an ans".to_owned())]);
}

#[tokio::test]
async fn an_error_inside_the_stream_ends_it() {
    let body = concat!(
        r#"data: {"choices":[{"index":0,"delta":{"content":"The ans"},"finish_reason":null}]}"#,
        "\n\n",
        r#"data: {"error":{"message":"The server had an error while processing your request.","type":"server_error","param":null,"code":null}}"#,
        "\n\n",
        r#"data: {"choices":[{"index":0,"delta":{"content":"never read"},"finish_reason":"stop"}]}"#,
        "\n\n",
        "data: [DONE]\n\n",
    );
    let server = serve(ROUTE, event_stream(body)).await;

    let (events, error) = events(&compatible(&server), &hello("llama3.2")).await;

    assert_eq!(events, [StreamEvent::Text("The ans".to_owned())]);
    assert_eq!(
        error,
        Some(
            ApiError::in_stream(
                ProviderKind::OpenAi,
                "The server had an error while processing your request."
            )
            .with_status(500)
            .with_code("server_error")
            .into()
        )
    );
}

#[tokio::test]
async fn a_server_that_answers_with_one_json_document_did_not_stream() {
    let completion = json!({
        "id": "chatcmpl-123", "object": "chat.completion", "model": "llama3.2",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "Hello"}, "finish_reason": "stop"}]
    });
    let server = serve(ROUTE, ResponseTemplate::new(200).set_body_json(completion)).await;
    let (events, error) = events(&compatible(&server), &hello("llama3.2")).await;
    assert_eq!(events, vec![]);
    let error = error.unwrap();
    assert_eq!(error.kind(), "decode");
    assert_eq!(
        error.to_string(),
        "cannot read the openai response: the server sent one JSON document where an event \
         stream was asked for"
    );

    // A gateway that reports its failure with status 200.
    let failure = json!({"error": {"message": "upstream is down", "type": "server_error"}});
    let server = serve(ROUTE, ResponseTemplate::new(200).set_body_json(failure)).await;
    let (_, error) = self::events(&compatible(&server), &hello("llama3.2")).await;
    assert_eq!(
        error,
        Some(
            ApiError::in_stream(ProviderKind::OpenAi, "upstream is down")
                .with_status(500)
                .with_code("server_error")
                .into()
        )
    );
}

#[tokio::test]
async fn events_are_read_whatever_the_server_labels_them() {
    let unlabelled = ResponseTemplate::new(200).set_body_raw(HELLO, "application/octet-stream");
    let server = serve(ROUTE, unlabelled).await;

    let turn = turn(&compatible(&server), &hello("llama3.2")).await;

    assert_eq!(turn.text, "Hello");
    assert_eq!(turn.stop, Some(StopReason::End));
}

#[tokio::test]
async fn a_chunk_that_is_not_json_is_a_decode_error() {
    let server = serve(ROUTE, event_stream("data: <html>\n\n")).await;

    let (_, error) = events(&compatible(&server), &hello("llama3.2")).await;

    assert_eq!(error.unwrap().kind(), "decode");
}
