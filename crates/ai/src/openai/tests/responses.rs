use gpterminal_core::settings::Effort;

use super::*;
use crate::provider::ToolCallDelta;
use crate::types::{Image, Part, ProviderState, StopReason, ToolCall, ToolDef, Usage};

const ROUTE: &str = "/v1/responses";

fn own(server: &MockServer) -> OpenAi {
    provider(&server.uri(), Api::Responses, true)
}

/// A response stream in the framing of the API: the event name, then the
/// payload that repeats it as `type` and numbers the events.
fn stream_of(events: &[Value]) -> String {
    events
        .iter()
        .enumerate()
        .map(|(number, event)| {
            let mut event = event.clone();
            event["sequence_number"] = json!(number);
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}

fn created() -> Value {
    json!({"type": "response.created", "response": {
        "id": "resp_67c9fdcecf488190bdd9a0409de3a1ec07b8b0ad4e5eb654", "object": "response",
        "created_at": 1741290958, "status": "in_progress", "error": null,
        "incomplete_details": null, "model": "gpt-6.2-sol", "output": [], "usage": null
    }})
}

fn completed(usage: Value) -> Value {
    json!({"type": "response.completed", "response": {
        "id": "resp_67c9fdcecf488190bdd9a0409de3a1ec07b8b0ad4e5eb654", "object": "response",
        "status": "completed", "output": [], "usage": usage
    }})
}

fn small_usage() -> Value {
    json!({
        "input_tokens": 37, "output_tokens": 11,
        "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 48,
        "input_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 0}
    })
}

/// The text example of the streaming reference.
fn text_stream() -> String {
    let message = "msg_67c9fdcf37fc8190ba82116e33fb28c507b8b0ad4e5eb654";
    let done_part =
        json!({"type": "output_text", "text": "Hi there!", "annotations": [], "logprobs": []});
    stream_of(&[
        created(),
        json!({"type": "response.in_progress", "response": {"id": "resp_1", "status": "in_progress"}}),
        json!({"type": "response.output_item.added", "output_index": 0, "item": {
            "id": message, "type": "message", "status": "in_progress", "role": "assistant", "content": []}}),
        json!({"type": "response.content_part.added", "item_id": message, "output_index": 0, "content_index": 0,
            "part": {"type": "output_text", "text": "", "annotations": [], "logprobs": []}}),
        json!({"type": "response.output_text.delta", "item_id": message, "output_index": 0, "content_index": 0,
            "delta": "Hi", "logprobs": []}),
        json!({"type": "response.output_text.delta", "item_id": message, "output_index": 0, "content_index": 0,
            "delta": " there!", "logprobs": []}),
        json!({"type": "response.output_text.done", "item_id": message, "output_index": 0, "content_index": 0,
            "text": "Hi there!", "logprobs": []}),
        json!({"type": "response.content_part.done", "item_id": message, "output_index": 0, "content_index": 0,
            "part": done_part}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": {
            "id": message, "type": "message", "status": "completed", "role": "assistant", "content": [done_part]}}),
        completed(small_usage()),
    ])
}

fn reasoning_item() -> Value {
    json!({
        "type": "reasoning", "id": "rs_1",
        "summary": [{"type": "summary_text", "text": "Listing the directory."}],
        "encrypted_content": "gAAAAABopaque"
    })
}

/// A reasoning item with a summary in two parts, then the function call
/// example of the function-calling guide.
fn tool_stream() -> String {
    let call = json!({"type": "function_call", "id": "fc_1234xyz", "call_id": "call_1234xyz",
        "name": "get_weather", "arguments": "{\"location\":\"Paris, France\"}"});
    stream_of(&[
        created(),
        json!({"type": "response.output_item.added", "output_index": 0, "item": {
            "type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "gAAAAABpartial"}}),
        json!({"type": "response.reasoning_summary_part.added", "item_id": "rs_1", "output_index": 0,
            "summary_index": 0, "part": {"type": "summary_text", "text": ""}}),
        json!({"type": "response.reasoning_summary_text.delta", "item_id": "rs_1", "output_index": 0,
            "summary_index": 0, "delta": "Checking the "}),
        json!({"type": "response.reasoning_summary_text.delta", "item_id": "rs_1", "output_index": 0,
            "summary_index": 0, "delta": "location."}),
        json!({"type": "response.reasoning_summary_part.added", "item_id": "rs_1", "output_index": 0,
            "summary_index": 1, "part": {"type": "summary_text", "text": ""}}),
        json!({"type": "response.reasoning_summary_text.delta", "item_id": "rs_1", "output_index": 0,
            "summary_index": 1, "delta": "Calling the tool."}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": reasoning_item()}),
        json!({"type": "response.output_item.added", "response_id": "resp_1234xyz", "output_index": 1, "item": {
            "type": "function_call", "id": "fc_1234xyz", "call_id": "call_1234xyz", "name": "get_weather", "arguments": ""}}),
        json!({"type": "response.function_call_arguments.delta", "response_id": "resp_1234xyz",
            "item_id": "fc_1234xyz", "output_index": 1, "delta": "{\""}),
        json!({"type": "response.function_call_arguments.delta", "response_id": "resp_1234xyz",
            "item_id": "fc_1234xyz", "output_index": 1, "delta": "location\":\"Paris, France\"}"}),
        json!({"type": "response.function_call_arguments.done", "response_id": "resp_1234xyz",
            "item_id": "fc_1234xyz", "output_index": 1, "arguments": "{\"location\":\"Paris, France\"}"}),
        json!({"type": "response.output_item.done", "response_id": "resp_1234xyz", "output_index": 1, "item": call}),
        completed(json!({
            "input_tokens": 291, "output_tokens": 23,
            "output_tokens_details": {"reasoning_tokens": 12}, "total_tokens": 314,
            "input_tokens_details": {"cached_tokens": 200, "cache_write_tokens": 50}
        })),
    ])
}

fn get_weather() -> ToolDef {
    ToolDef::new(
        "get_weather",
        "Get the weather for a location",
        json!({"type": "object", "properties": {"location": {"type": "string"}}, "required": ["location"]}),
    )
}

fn tool_state() -> Value {
    json!({"api": "responses", "items": [
        reasoning_item(),
        {"type": "function_call", "id": "fc_1234xyz", "call_id": "call_1234xyz"}
    ]})
}

#[tokio::test]
async fn the_reference_text_stream_becomes_text_state_usage_and_a_stop() {
    let server = serve(ROUTE, event_stream(text_stream())).await;

    let (events, error) = events(&own(&server), &hello("gpt-6.2-sol")).await;

    assert_eq!(error, None);
    assert_eq!(
        events,
        [
            StreamEvent::Text("Hi".to_owned()),
            StreamEvent::Text(" there!".to_owned()),
            StreamEvent::ProviderState(json!({"api": "responses", "items": [
                {"type": "message", "id": "msg_67c9fdcf37fc8190ba82116e33fb28c507b8b0ad4e5eb654", "chars": 9}
            ]})),
            StreamEvent::Usage(Usage {
                input: 37,
                output: 11,
                ..Usage::default()
            }),
            StreamEvent::stop(StopReason::End),
        ]
    );
}

#[tokio::test]
async fn a_function_call_arrives_with_its_reasoning_to_replay() {
    let server = serve(ROUTE, event_stream(tool_stream())).await;
    let provider = own(&server);

    let (events, error) = events(&provider, &hello("gpt-6.2-sol")).await;

    assert_eq!(error, None);
    assert_eq!(
        events,
        [
            StreamEvent::Reasoning("Checking the ".to_owned()),
            StreamEvent::Reasoning("location.".to_owned()),
            StreamEvent::Reasoning("\n\n".to_owned()),
            StreamEvent::Reasoning("Calling the tool.".to_owned()),
            StreamEvent::ToolCall(ToolCallDelta {
                index: Some(1),
                id: Some("call_1234xyz".to_owned()),
                name: Some("get_weather".to_owned()),
                arguments: String::new(),
            }),
            StreamEvent::ToolCall(ToolCallDelta {
                index: Some(1),
                arguments: "{\"".to_owned(),
                ..ToolCallDelta::default()
            }),
            StreamEvent::ToolCall(ToolCallDelta {
                index: Some(1),
                arguments: "location\":\"Paris, France\"}".to_owned(),
                ..ToolCallDelta::default()
            }),
            // The finished reasoning item, not the partial copy that
            // announced it, and only once the call it led to is complete.
            StreamEvent::ProviderState(tool_state()),
            StreamEvent::Usage(Usage {
                input: 41,
                cached_input: 200,
                cache_write: 50,
                output: 23,
                reasoning: 12,
            }),
            StreamEvent::stop(StopReason::End),
        ]
    );

    let turn = turn(&provider, &hello("gpt-6.2-sol")).await;
    assert_eq!(
        turn.tool_calls,
        [ToolCall::new(
            "call_1234xyz",
            "get_weather",
            r#"{"location":"Paris, France"}"#
        )]
    );
    assert_eq!(
        turn.stop,
        Some(StopReason::ToolUse),
        "the calls are the stop reason; the API reports a plain completion"
    );
}

#[tokio::test]
async fn a_stateless_tool_turn_is_sent_as_the_reference_composes_it() {
    let server = serve(ROUTE, event_stream(text_stream())).await;
    let call = ToolCall::new(
        "call_1234xyz",
        "get_weather",
        r#"{"location":"Paris, France"}"#,
    );
    let mut asked = Message::assistant_tool_calls("", vec![call.clone()]);
    asked.provider_state = Some(ProviderState::new(ProviderKind::OpenAi, tool_state()));
    let mut request = ChatRequest::new(
        "gpt-6.2-sol",
        vec![
            Message::system("<system prompt>"),
            Message::user(vec![
                Part::Text("What does this screenshot show?".to_owned()),
                Part::Image(Image::from_bytes("image/png", &[0, 0, 0])),
            ]),
            asked,
            Message::tool_result(&call, "18 degrees, sunny"),
        ],
    );
    request.tools = vec![get_weather()];
    request.effort = Effort::Medium;
    request.max_tokens = Some(7_000);
    request.temperature = Some(0.7);

    turn(&own(&server), &request).await;

    assert_eq!(
        sent(&server).await,
        json!({
            "model": "gpt-6.2-sol",
            "store": false,
            "stream": true,
            "stream_options": {"include_obfuscation": false},
            "max_output_tokens": 32_000,
            "reasoning": {"effort": "medium", "summary": "auto"},
            "tools": [{
                "type": "function", "name": "get_weather", "description": "Get the weather for a location",
                "strict": false,
                "parameters": {"type": "object", "properties": {"location": {"type": "string"}}, "required": ["location"]}
            }],
            "input": [
                {"role": "developer", "content": "<system prompt>"},
                {"role": "user", "content": [
                    {"type": "input_text", "text": "What does this screenshot show?"},
                    {"type": "input_image", "image_url": "data:image/png;base64,AAAA", "detail": "auto"}
                ]},
                reasoning_item(),
                {"type": "function_call", "id": "fc_1234xyz", "call_id": "call_1234xyz",
                 "name": "get_weather", "arguments": "{\"location\":\"Paris, France\"}"},
                {"type": "function_call_output", "call_id": "call_1234xyz", "output": "18 degrees, sunny"}
            ]
        })
    );
}

#[tokio::test]
async fn a_message_is_replayed_with_its_id_and_the_text_the_conversation_holds() {
    let server = serve(ROUTE, event_stream(text_stream())).await;
    let mut said = Message::assistant("The key is \u{ab}REDACTED\u{bb}.");
    said.provider_state = Some(ProviderState::new(
        ProviderKind::OpenAi,
        json!({"api": "responses", "items": [
            reasoning_item(),
            {"type": "message", "id": "msg_1", "phase": "final_answer", "chars": 40}
        ]}),
    ));
    let request = ChatRequest::new(
        "gpt-6.2-sol",
        vec![
            Message::user("What is the key?"),
            said,
            Message::user("Thanks."),
        ],
    );

    turn(&own(&server), &request).await;

    assert_eq!(
        sent(&server).await["input"],
        json!([
            {"role": "user", "content": "What is the key?"},
            reasoning_item(),
            {"type": "message", "id": "msg_1", "role": "assistant", "status": "completed", "phase": "final_answer",
             "content": [{"type": "output_text", "text": "The key is \u{ab}REDACTED\u{bb}.", "annotations": []}]},
            {"role": "user", "content": "Thanks."}
        ])
    );
}

#[tokio::test]
async fn two_messages_of_one_response_are_kept_apart_and_replayed_apart() {
    let stream = stream_of(&[
        created(),
        json!({"type": "response.output_text.delta", "output_index": 0, "delta": "Looking at the caf\u{e9}."}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": {
            "id": "msg_a", "type": "message", "role": "assistant", "phase": "commentary", "content": []}}),
        json!({"type": "response.output_text.delta", "output_index": 1, "delta": "It is "}),
        json!({"type": "response.output_text.delta", "output_index": 1, "delta": "open."}),
        json!({"type": "response.output_item.done", "output_index": 1, "item": {
            "id": "msg_b", "type": "message", "role": "assistant", "phase": "final_answer", "content": []}}),
        completed(small_usage()),
    ]);
    let server = serve(ROUTE, event_stream(stream)).await;
    let provider = own(&server);

    let answer = turn(&provider, &hello("gpt-6.2-sol")).await;
    assert_eq!(answer.text, "Looking at the caf\u{e9}.\n\nIt is open.");

    let request = ChatRequest::new(
        "gpt-6.2-sol",
        vec![
            Message::user("Hello"),
            answer.into_message(ProviderKind::OpenAi),
            Message::user("Until when?"),
        ],
    );
    turn(&provider, &request).await;

    let message = |id: &str, phase: &str, text: &str| {
        json!({"type": "message", "id": id, "role": "assistant", "status": "completed", "phase": phase,
            "content": [{"type": "output_text", "text": text, "annotations": []}]})
    };
    assert_eq!(
        bodies(&server).await[1]["input"],
        json!([
            {"role": "user", "content": "Hello"},
            message("msg_a", "commentary", "Looking at the caf\u{e9}."),
            message("msg_b", "final_answer", "It is open."),
            {"role": "user", "content": "Until when?"}
        ])
    );
}

#[tokio::test]
async fn state_that_no_longer_matches_its_message_is_left_out() {
    let server = serve(ROUTE, event_stream(text_stream())).await;
    let kept = ToolCall::new("call_kept", "get_weather", "");
    let state = |data: Value| Some(ProviderState::new(ProviderKind::OpenAi, data));

    // The state names a call the conversation dropped as incomplete.
    let mut lost_a_call = Message::assistant_tool_calls("", vec![kept.clone()]);
    lost_a_call.provider_state = state(json!({"api": "responses", "items": [
        reasoning_item(),
        {"type": "function_call", "id": "fc_1", "call_id": "call_kept"},
        {"type": "function_call", "id": "fc_2", "call_id": "call_dropped"}
    ]}));
    // Cancelled while the answer streamed: text the state knows nothing of.
    let mut cut_short = Message::assistant("Half an ans");
    cut_short.provider_state = state(json!({"api": "responses", "items": [reasoning_item()]}));
    // Written by the other wire format, another provider, or another shape.
    let mut foreign = Message::assistant("From elsewhere.");
    foreign.provider_state = Some(ProviderState::new(
        ProviderKind::Anthropic,
        json!({"api": "responses", "items": [reasoning_item()]}),
    ));
    let mut unknown_shape = Message::assistant("From an older version.");
    unknown_shape.provider_state = state(json!({"items": "rs_1"}));

    let request = ChatRequest::new(
        "gpt-6.2-sol",
        vec![
            Message::user("Hello"),
            lost_a_call,
            Message::tool_result(&kept, "sunny"),
            cut_short,
            foreign,
            unknown_shape,
        ],
    );
    turn(&own(&server), &request).await;

    assert_eq!(
        sent(&server).await["input"],
        json!([
            {"role": "user", "content": "Hello"},
            {"type": "function_call", "call_id": "call_kept", "name": "get_weather", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "call_kept", "output": "sunny"},
            {"role": "assistant", "content": "Half an ans"},
            {"role": "assistant", "content": "From elsewhere."},
            {"role": "assistant", "content": "From an older version."}
        ])
    );
}

#[tokio::test]
async fn each_model_family_is_sent_what_it_accepts() {
    let server = serve(ROUTE, event_stream(text_stream())).await;
    let provider = own(&server);
    let mut request = ChatRequest::new(
        "gpt-6.2-sol",
        vec![Message::system("SYS"), Message::user("Reply in JSON.")],
    );
    request.temperature = Some(0.2);
    request.json = true;
    let mut top = request.clone();
    top.effort = Effort::Max;
    top.max_tokens = Some(1);
    let mut older = top.clone();
    older.model = "gpt-5.5".to_owned();
    let mut legacy = top.clone();
    legacy.model = "gpt-4o-mini".to_owned();
    let mut quiet = request.clone();
    quiet.model = "gpt-5.2".to_owned();

    for request in [&request, &top, &older, &legacy, &quiet] {
        turn(&provider, request).await;
    }

    let bodies = bodies(&server).await;
    // Effort `none` sends no effort; the summary is still asked for.
    assert_eq!(bodies[0]["reasoning"], json!({"summary": "auto"}));
    assert_eq!(bodies[0].get("temperature"), None);
    assert_eq!(bodies[0].get("max_output_tokens"), None);
    assert_eq!(
        bodies[0]["text"],
        json!({"format": {"type": "json_object"}})
    );
    assert_eq!(
        bodies[0]["input"][0],
        json!({"role": "developer", "content": "SYS"})
    );

    assert_eq!(bodies[1]["reasoning"]["effort"], "max");
    assert_eq!(bodies[1]["max_output_tokens"], 100_001);
    assert_eq!(bodies[2]["reasoning"]["effort"], "xhigh");

    // The GPT-4 generation has no reasoning to configure.
    assert_eq!(bodies[3].get("reasoning"), None);
    assert_eq!(bodies[3]["temperature"], 0.2);
    assert_eq!(bodies[3]["max_output_tokens"], 16, "the API's minimum");
    assert_eq!(
        bodies[3]["input"][0],
        json!({"role": "system", "content": "SYS"})
    );

    // GPT-5.2 does not reason unless asked to, and then takes a temperature.
    assert_eq!(bodies[4]["reasoning"], json!({"summary": "auto"}));
    assert_eq!(bodies[4]["temperature"], 0.2);
}

#[tokio::test]
async fn a_compatible_server_gets_the_plain_form_of_the_request() {
    let server = serve(ROUTE, event_stream(text_stream())).await;
    let mut request = ChatRequest::new(
        "qwen3",
        vec![Message::system("SYS"), Message::user("Hello")],
    );
    request.effort = Effort::Minimal;
    request.temperature = Some(0.0);
    request.max_tokens = Some(500);

    turn(&provider(&server.uri(), Api::Responses, false), &request).await;

    assert_eq!(
        sent(&server).await,
        json!({
            "model": "qwen3",
            "store": false,
            "stream": true,
            "max_output_tokens": 500,
            "reasoning": {"effort": "low"},
            "temperature": 0.0,
            "input": [
                {"role": "system", "content": "SYS"},
                {"role": "user", "content": "Hello"}
            ]
        })
    );
}

#[tokio::test]
async fn an_openai_reasoning_model_behind_a_gateway_gets_room_for_its_reasoning() {
    let server = serve(ROUTE, event_stream(text_stream())).await;
    let mut request = ChatRequest::new(
        "gpt-6-luna",
        vec![Message::system("SYS"), Message::user("Hello")],
    );
    request.effort = Effort::High;
    request.temperature = Some(0.7);
    request.max_tokens = Some(500);

    turn(&provider(&server.uri(), Api::Responses, false), &request).await;

    // No summary is asked of a gateway, and nothing that only OpenAI's
    // endpoint is known to take.
    assert_eq!(
        sent(&server).await,
        json!({
            "model": "gpt-6-luna",
            "store": false,
            "stream": true,
            "max_output_tokens": 50_500,
            "reasoning": {"effort": "high"},
            "input": [
                {"role": "system", "content": "SYS"},
                {"role": "user", "content": "Hello"}
            ]
        })
    );
}

#[tokio::test]
async fn an_account_that_may_not_have_summaries_is_asked_once() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(ROUTE))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {
                "message": "Your organization must be verified to generate reasoning summaries.",
                "type": "invalid_request_error", "param": "reasoning.summary", "code": "unsupported_value"
            }
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(ROUTE))
        .respond_with(event_stream(text_stream()))
        .mount(&server)
        .await;
    let provider = own(&server);
    let mut request = hello("gpt-6.2-sol");
    request.effort = Effort::High;

    let first = turn(&provider, &request).await;
    let second = turn(&provider, &request).await;

    assert_eq!(first.text, "Hi there!");
    assert_eq!(second.text, "Hi there!");
    let bodies = bodies(&server).await;
    assert_eq!(bodies.len(), 3);
    assert_eq!(
        bodies[0]["reasoning"],
        json!({"effort": "high", "summary": "auto"})
    );
    assert_eq!(bodies[1]["reasoning"], json!({"effort": "high"}));
    assert_eq!(bodies[2]["reasoning"], json!({"effort": "high"}));
}

#[tokio::test]
async fn another_rejected_parameter_is_not_mistaken_for_the_summary() {
    let server = serve(
        ROUTE,
        ResponseTemplate::new(400).set_body_json(json!({
            "error": {"message": "Unsupported value: 'max'.", "type": "invalid_request_error",
                      "param": "reasoning.effort", "code": "unsupported_value"}
        })),
    )
    .await;

    let (_, error) = events(&own(&server), &hello("gpt-6.2-sol")).await;

    assert_eq!(error.unwrap().status(), Some(400));
    assert_eq!(bodies(&server).await.len(), 1);
}

#[tokio::test]
async fn an_incomplete_response_says_why() {
    let cases = [
        ("max_output_tokens", StopReason::MaxTokens, None),
        ("content_filter", StopReason::Filtered, None),
        ("max_messages", StopReason::Other, Some("max_messages")),
    ];
    for (reason, stop, detail) in cases {
        let stream = stream_of(&[
            created(),
            json!({"type": "response.output_text.delta", "output_index": 0, "delta": "{\"files\": ["}),
            json!({"type": "response.incomplete", "response": {
                "status": "incomplete", "incomplete_details": {"reason": reason},
                "usage": {"input_tokens": 10, "output_tokens": 16}}}),
        ]);
        let server = serve(ROUTE, event_stream(stream)).await;

        let turn = turn(&own(&server), &hello("gpt-6.2-sol")).await;

        assert_eq!(turn.stop, Some(stop), "{reason}");
        assert_eq!(turn.stop_detail.as_deref(), detail);
        assert_eq!(turn.text, "{\"files\": [");
        assert_eq!(turn.usage.map(|usage| usage.output), Some(16));
    }
}

#[tokio::test]
async fn a_refusal_is_a_stop_reason_with_the_model_s_words() {
    let stream = stream_of(&[
        created(),
        json!({"type": "response.refusal.delta", "output_index": 0, "content_index": 0, "delta": "I can't help "}),
        json!({"type": "response.refusal.delta", "output_index": 0, "content_index": 0, "delta": "with that."}),
        json!({"type": "response.refusal.done", "output_index": 0, "content_index": 0, "refusal": "I can't help with that."}),
        completed(small_usage()),
    ]);
    let server = serve(ROUTE, event_stream(stream)).await;

    let turn = turn(&own(&server), &hello("gpt-6.2-sol")).await;

    assert_eq!(turn.stop, Some(StopReason::Refusal));
    assert_eq!(turn.stop_detail.as_deref(), Some("I can't help with that."));
    assert_eq!(turn.text, "");
}

#[tokio::test]
async fn a_failed_response_is_an_error_and_a_first_event_failure_may_be_retried() {
    let failed = stream_of(&[
        created(),
        json!({"type": "response.failed", "response": {
            "status": "failed", "usage": {"input_tokens": 12, "output_tokens": 0},
            "error": {"code": "server_error", "message": "The model failed to generate a response."}}}),
    ]);
    let server = serve(ROUTE, event_stream(failed)).await;
    let (events, error) = events(&own(&server), &hello("gpt-6.2-sol")).await;
    assert_eq!(
        events,
        vec![],
        "nothing precedes the error, not even its usage, so it may be retried"
    );
    let error = error.unwrap();
    assert_eq!(
        error,
        ApiError::in_stream(
            ProviderKind::OpenAi,
            "The model failed to generate a response."
        )
        .with_status(500)
        .with_code("server_error")
        .into()
    );
    assert!(error.is_retryable());

    let rejected = stream_of(&[
        created(),
        json!({"type": "response.output_text.delta", "output_index": 0, "delta": "The ans"}),
        json!({"type": "error", "code": "invalid_prompt", "message": "The prompt was flagged.", "param": null}),
    ]);
    let server = serve(ROUTE, event_stream(rejected)).await;
    let (events, error) = super::events(&own(&server), &hello("gpt-6.2-sol")).await;
    assert_eq!(events, [StreamEvent::Text("The ans".to_owned())]);
    let error = error.unwrap();
    assert_eq!(
        error,
        ApiError::in_stream(ProviderKind::OpenAi, "The prompt was flagged.")
            .with_code("invalid_prompt")
            .into()
    );
    assert!(!error.is_retryable());

    // Once the answer has begun there is no retry to protect, and what the
    // failed response cost is reported.
    let failed_late = stream_of(&[
        created(),
        json!({"type": "response.output_text.delta", "output_index": 0, "delta": "The ans"}),
        json!({"type": "response.failed", "response": {
            "status": "failed", "usage": {"input_tokens": 12, "output_tokens": 3},
            "error": {"code": "server_error", "message": "The model failed to generate a response."}}}),
    ]);
    let server = serve(ROUTE, event_stream(failed_late)).await;
    let (events, error) = super::events(&own(&server), &hello("gpt-6.2-sol")).await;
    assert_eq!(
        events,
        [
            StreamEvent::Text("The ans".to_owned()),
            StreamEvent::Usage(Usage {
                input: 12,
                output: 3,
                ..Usage::default()
            })
        ]
    );
    assert_eq!(error.and_then(|error| error.status()), Some(500));
}

#[tokio::test]
async fn a_stream_that_ends_without_a_terminal_event_has_no_stop() {
    let stream = stream_of(&[
        created(),
        json!({"type": "response.output_text.delta", "output_index": 0, "delta": "Half an ans"}),
    ]);
    let server = serve(ROUTE, event_stream(stream)).await;

    let turn = turn(&own(&server), &hello("gpt-6.2-sol")).await;

    assert_eq!(turn.text, "Half an ans");
    assert_eq!(turn.stop, None);
    assert_eq!(turn.provider_state, None);
}

#[tokio::test]
async fn items_that_arrive_whole_and_unknown_events_are_understood() {
    let stream = stream_of(&[
        created(),
        json!({"type": "response.some_future_event", "output_index": 0, "delta": {"not": "text"}}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": {
            "id": "msg_1", "type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": "Checking.", "annotations": []}]}}),
        json!({"type": "response.output_item.done", "output_index": 1, "item": {
            "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "get_weather",
            "arguments": "{\"location\":\"Oslo\"}"}}),
        completed(small_usage()),
    ]);
    let server = serve(ROUTE, event_stream(format!("{stream}data: [DONE]\n\n"))).await;

    let turn = turn(&own(&server), &hello("gpt-6.2-sol")).await;

    assert_eq!(turn.text, "Checking.");
    assert_eq!(
        turn.tool_calls,
        [ToolCall::new(
            "call_1",
            "get_weather",
            r#"{"location":"Oslo"}"#
        )]
    );
    assert_eq!(
        turn.provider_state,
        Some(json!({"api": "responses", "items": [
            {"type": "message", "id": "msg_1", "chars": 9},
            {"type": "function_call", "id": "fc_1", "call_id": "call_1"}
        ]}))
    );
}
