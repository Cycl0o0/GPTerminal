use gpterminal_core::settings::ProviderKind;
use serde_json::{Value, json};

use super::*;
use crate::anthropic::request::{self, Options};
use crate::turn::{Turn, TurnBuilder};
use crate::types::{ChatRequest, Message, ToolCall};

/// Runs the bytes of a response through the decoder, as `events` does, and
/// returns what came out and how it ended.
fn decode(body: &str) -> (Vec<StreamEvent>, Option<AiError>) {
    let mut decoder = Decoder::default();
    let mut out = VecDeque::new();
    let read = decoder
        .feed(body.as_bytes(), &mut out)
        .and_then(|()| decoder.end_of_body(&mut out));
    (out.into(), read.err())
}

fn events(body: &str) -> Vec<StreamEvent> {
    let (events, error) = decode(body);
    assert_eq!(error, None);
    events
}

fn turn(events: &[StreamEvent]) -> Turn {
    let mut builder = TurnBuilder::new();
    events.iter().for_each(|event| builder.push(event));
    builder.finish()
}

/// The wire form of a list of events, each under its own name.
fn sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}

fn message_start() -> Value {
    json!({"type": "message_start", "message": {
        "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-sonnet-5-5",
        "content": [], "stop_reason": null, "stop_sequence": null,
        "usage": {"input_tokens": 25, "output_tokens": 1},
    }})
}

fn block_start(index: usize, block: Value) -> Value {
    json!({"type": "content_block_start", "index": index, "content_block": block})
}

fn delta(index: usize, delta: Value) -> Value {
    json!({"type": "content_block_delta", "index": index, "delta": delta})
}

fn block_stop(index: usize) -> Value {
    json!({"type": "content_block_stop", "index": index})
}

fn text_block(index: usize, text: &str) -> [Value; 3] {
    [
        block_start(index, json!({"type": "text", "text": ""})),
        delta(index, json!({"type": "text_delta", "text": text})),
        block_stop(index),
    ]
}

fn message_end(stop_reason: &str) -> [Value; 2] {
    [
        json!({"type": "message_delta", "delta": {"stop_reason": stop_reason, "stop_sequence": null}, "usage": {"output_tokens": 40}}),
        json!({"type": "message_stop"}),
    ]
}

fn tool_delta(index: usize, arguments: &str) -> StreamEvent {
    StreamEvent::ToolCall(ToolCallDelta {
        index: Some(index),
        arguments: arguments.to_owned(),
        ..ToolCallDelta::default()
    })
}

fn usage(input: u64, output: u64) -> StreamEvent {
    StreamEvent::Usage(Usage {
        input,
        output,
        ..Usage::default()
    })
}

/// The example of the streaming documentation, with the tool input
/// completed.
const TEXT_AND_TOOL_CALL: &str = r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_014p7gG3wDgGV9EUtLvnow3U","type":"message","role":"assistant","model":"claude-opus-5","stop_sequence":null,"usage":{"input_tokens":472,"output_tokens":2},"content":[],"stop_reason":null}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

event: ping
data: {"type": "ping"}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Okay"}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":", let's check the weather."}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_01T1x1fJ34qAmk2tNTrN7Up6","name":"get_weather","input":{}}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"location\":"}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":" \"San"}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":" Francisco, CA\"}"}}

event: content_block_stop
data: {"type":"content_block_stop","index":1}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":89}}

event: message_stop
data: {"type":"message_stop"}

"#;

#[test]
fn text_and_a_tool_call_arrive_as_documented() {
    let events = events(TEXT_AND_TOOL_CALL);
    assert_eq!(
        events,
        [
            usage(472, 2),
            StreamEvent::Text("Okay".into()),
            StreamEvent::Text(", let's check the weather.".into()),
            StreamEvent::ToolCall(ToolCallDelta {
                index: Some(0),
                id: Some("toolu_01T1x1fJ34qAmk2tNTrN7Up6".into()),
                name: Some("get_weather".into()),
                arguments: String::new(),
            }),
            tool_delta(0, "{\"location\":"),
            tool_delta(0, " \"San"),
            tool_delta(0, " Francisco, CA\"}"),
            usage(0, 89),
            StreamEvent::stop(StopReason::ToolUse),
        ]
    );
    let turn = turn(&events);
    assert_eq!(turn.text, "Okay, let's check the weather.");
    assert_eq!(
        turn.tool_calls,
        [ToolCall::new(
            "toolu_01T1x1fJ34qAmk2tNTrN7Up6",
            "get_weather",
            "{\"location\": \"San Francisco, CA\"}"
        )]
    );
    assert_eq!(turn.stop, Some(StopReason::ToolUse));
    assert_eq!(
        turn.usage,
        Some(Usage {
            input: 472,
            output: 89,
            ..Usage::default()
        })
    );
    // One text block followed by calls is what a message without state is
    // sent back as.
    assert_eq!(turn.provider_state, None);
}

/// Thinking with a summary, text, a thinking block whose text is omitted,
/// a redacted block, more text and two parallel calls.
fn thinking_turn() -> String {
    let mut events = vec![message_start()];
    events.extend([
        block_start(
            0,
            json!({"type": "thinking", "thinking": "", "signature": ""}),
        ),
        delta(
            0,
            json!({"type": "thinking_delta", "thinking": "The user wants "}),
        ),
        delta(
            0,
            json!({"type": "thinking_delta", "thinking": "a review."}),
        ),
        delta(
            0,
            json!({"type": "signature_delta", "signature": "EqQBCgIYAhIM1gbc=="}),
        ),
        block_stop(0),
    ]);
    events.extend(text_block(1, "Let me look."));
    events.extend([
        block_start(
            2,
            json!({"type": "thinking", "thinking": "", "signature": ""}),
        ),
        delta(2, json!({"type": "thinking_delta", "thinking": ""})),
        delta(
            2,
            json!({"type": "signature_delta", "signature": "ErUBCkYIBRgC"}),
        ),
        block_stop(2),
        block_start(
            3,
            json!({"type": "redacted_thinking", "data": "EmwKAhgBEgy3va3pzix"}),
        ),
        block_stop(3),
    ]);
    events.extend(text_block(4, "Two files matter."));
    events.extend([
        block_start(
            5,
            json!({"type": "tool_use", "id": "toolu_01A", "name": "read_file", "input": {}}),
        ),
        delta(
            5,
            json!({"type": "input_json_delta", "partial_json": "{\"path\":\"b.rs\","}),
        ),
        delta(
            5,
            json!({"type": "input_json_delta", "partial_json": "\"limit\":40}"}),
        ),
        block_stop(5),
        block_start(
            6,
            json!({"type": "tool_use", "id": "toolu_01B", "name": "read_file", "input": {}}),
        ),
        delta(
            6,
            json!({"type": "input_json_delta", "partial_json": "{\"path\":\"a.rs\"}"}),
        ),
        block_stop(6),
    ]);
    events.extend(message_end("tool_use"));
    sse(&events)
}

#[test]
fn thinking_is_shown_as_reasoning_and_kept_as_state() {
    let events = events(&thinking_turn());
    let reasoning: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::Reasoning(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(reasoning, ["The user wants ", "a review."]);

    let turn = turn(&events);
    assert_eq!(turn.reasoning, "The user wants a review.");
    assert_eq!(turn.text, "Let me look.\n\nTwo files matter.");
    assert_eq!(
        turn.provider_state,
        Some(json!({"blocks": [
            {"type": "thinking", "thinking": "The user wants a review.", "signature": "EqQBCgIYAhIM1gbc=="},
            {"type": "text", "len": 12},
            {"type": "thinking", "thinking": "", "signature": "ErUBCkYIBRgC"},
            {"type": "redacted_thinking", "data": "EmwKAhgBEgy3va3pzix"},
            {"type": "text", "len": 17},
            {"type": "tool_use"},
            {"type": "tool_use"},
        ]}))
    );
}

#[test]
fn a_received_turn_is_sent_back_exactly_as_the_api_produced_it() {
    let received = turn(&events(&thinking_turn())).into_message(ProviderKind::Anthropic);
    let next = ChatRequest::new(
        "claude-sonnet-5-5",
        vec![Message::user("Review this."), received],
    );
    let options = Options {
        vendor_endpoint: true,
        replay_thinking: true,
    };
    let sent = serde_json::to_string(&request::build(&next, options).unwrap()).unwrap();
    let produced = concat!(
        r#"{"role":"assistant","content":["#,
        r#"{"type":"thinking","thinking":"The user wants a review.","signature":"EqQBCgIYAhIM1gbc=="},"#,
        r#"{"type":"text","text":"Let me look."},"#,
        r#"{"type":"thinking","thinking":"","signature":"ErUBCkYIBRgC"},"#,
        r#"{"type":"redacted_thinking","data":"EmwKAhgBEgy3va3pzix"},"#,
        r#"{"type":"text","text":"Two files matter."},"#,
        r#"{"type":"tool_use","id":"toolu_01A","name":"read_file","input":{"path":"b.rs","limit":40}},"#,
        r#"{"type":"tool_use","id":"toolu_01B","name":"read_file","input":{"path":"a.rs"},"cache_control":{"type":"ephemeral"}}"#,
        r#"]}"#,
    );
    assert!(sent.ends_with(&format!("{produced}]}}")), "{sent}");
}

#[test]
fn state_follows_every_thinking_block_so_a_stopped_turn_keeps_its_thinking() {
    let body = thinking_turn();
    // Cut the response off inside the second text block.
    let cut = body.find("Two files").unwrap();
    let cut = body[..cut].rfind("event: content_block_delta").unwrap();
    let (events, error) = decode(&body[..cut]);
    assert_eq!(error, None);
    let stopped = turn(&events);
    assert_eq!(stopped.stop, None);
    assert_eq!(stopped.text, "Let me look.");
    assert_eq!(
        stopped.provider_state,
        Some(json!({"blocks": [
            {"type": "thinking", "thinking": "The user wants a review.", "signature": "EqQBCgIYAhIM1gbc=="},
            {"type": "text", "len": 12},
            {"type": "thinking", "thinking": "", "signature": "ErUBCkYIBRgC"},
            {"type": "redacted_thinking", "data": "EmwKAhgBEgy3va3pzix"},
        ]}))
    );
}

fn states(events: &[StreamEvent]) -> Vec<usize> {
    events
        .iter()
        .enumerate()
        .filter(|(_, event)| matches!(event, StreamEvent::ProviderState(_)))
        .map(|(position, _)| position)
        .collect()
}

#[test]
fn state_is_sent_with_each_thinking_block_and_once_more_when_the_turn_ends() {
    let events = events(&thinking_turn());
    let sent = states(&events);
    // Three blocks of thinking, then the layout of what followed them.
    assert_eq!(sent.len(), 4, "{events:?}");
    assert_eq!(
        events[sent[0]],
        StreamEvent::ProviderState(json!({"blocks": [
            {"type": "thinking", "thinking": "The user wants a review.", "signature": "EqQBCgIYAhIM1gbc=="},
        ]}))
    );
    assert_eq!(
        sent[3],
        events.len() - 2,
        "the last state precedes the stop"
    );
    assert!(matches!(events.last(), Some(StreamEvent::Stop { .. })));
}

#[test]
fn a_turn_of_many_text_blocks_sends_its_layout_once() {
    let mut script = vec![message_start()];
    for index in 0..200 {
        script.extend(text_block(index, "More."));
    }
    script.extend(message_end("end_turn"));
    let events = events(&sse(&script));
    assert_eq!(states(&events), [events.len() - 2]);
    let turn = turn(&events);
    assert_eq!(turn.text.matches("More.").count(), 200);
    assert_eq!(
        turn.provider_state.unwrap()["blocks"]
            .as_array()
            .unwrap()
            .len(),
        200
    );
}

#[test]
fn a_thinking_turn_that_ends_with_its_thinking_sends_no_second_state() {
    let script = [
        message_start(),
        block_start(
            0,
            json!({"type": "redacted_thinking", "data": "EmwKAhgBEgy3va3pzix"}),
        ),
        block_stop(0),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}),
        json!({"type": "message_stop"}),
    ];
    assert_eq!(
        events(&sse(&script)),
        [
            usage(25, 1),
            StreamEvent::ProviderState(json!({"blocks": [
                {"type": "redacted_thinking", "data": "EmwKAhgBEgy3va3pzix"},
            ]})),
            StreamEvent::stop(StopReason::End),
        ]
    );
}

#[test]
fn later_blocks_of_reasoning_and_text_are_set_off_from_the_ones_before() {
    let mut script = vec![message_start()];
    for (index, thought) in ["First idea.", "Second idea."].into_iter().enumerate() {
        script.extend([
            block_start(
                index,
                json!({"type": "thinking", "thinking": "", "signature": ""}),
            ),
            delta(
                index,
                json!({"type": "thinking_delta", "thinking": thought}),
            ),
            delta(
                index,
                json!({"type": "signature_delta", "signature": "sig"}),
            ),
            block_stop(index),
        ]);
    }
    script.extend(text_block(2, "One."));
    // A block that stays empty adds neither text nor a separator.
    script.extend([
        block_start(3, json!({"type": "text", "text": ""})),
        block_stop(3),
    ]);
    script.extend(text_block(4, "Two."));
    script.extend(message_end("end_turn"));
    let turn = turn(&events(&sse(&script)));
    assert_eq!(turn.reasoning, "First idea.\n\nSecond idea.");
    assert_eq!(turn.text, "One.\n\nTwo.");
    assert_eq!(turn.stop, Some(StopReason::End));
}

#[test]
fn every_stop_reason_reaches_the_caller() {
    let stop_with = |delta: Value| {
        let script = [
            message_start(),
            json!({"type": "message_delta", "delta": delta, "usage": {"output_tokens": 3}}),
            json!({"type": "message_stop"}),
        ];
        events(&sse(&script)).pop().unwrap()
    };
    let stop = |reason, detail: Option<&str>| StreamEvent::Stop {
        reason,
        detail: detail.map(str::to_owned),
    };
    for (delta, expected) in [
        (
            json!({"stop_reason": "end_turn"}),
            stop(StopReason::End, None),
        ),
        (
            json!({"stop_reason": "stop_sequence", "stop_sequence": "END"}),
            stop(StopReason::End, None),
        ),
        (
            json!({"stop_reason": "tool_use"}),
            stop(StopReason::ToolUse, None),
        ),
        (
            json!({"stop_reason": "max_tokens"}),
            stop(StopReason::MaxTokens, None),
        ),
        (
            json!({"stop_reason": "model_context_window_exceeded"}),
            stop(StopReason::ContextWindow, None),
        ),
        (
            json!({"stop_reason": "refusal", "stop_details": {"type": "refusal", "category": "cyber", "explanation": "This request touches on exploit development."}}),
            stop(
                StopReason::Refusal,
                Some("This request touches on exploit development."),
            ),
        ),
        (
            json!({"stop_reason": "refusal", "stop_details": {"type": "refusal", "category": "bio", "explanation": null}}),
            stop(StopReason::Refusal, Some("bio")),
        ),
        (
            json!({"stop_reason": "refusal", "stop_details": null}),
            stop(StopReason::Refusal, None),
        ),
        (
            json!({"stop_reason": "pause_turn"}),
            stop(StopReason::Other, Some("pause_turn")),
        ),
        (
            json!({"stop_reason": "something_new"}),
            stop(StopReason::Other, Some("something_new")),
        ),
        (json!({"stop_reason": null}), stop(StopReason::Other, None)),
    ] {
        assert_eq!(stop_with(delta.clone()), expected, "{delta}");
    }
}

#[test]
fn output_cut_at_the_limit_keeps_the_partial_call_and_says_so() {
    let script = [
        message_start(),
        block_start(
            0,
            json!({"type": "tool_use", "id": "toolu_1", "name": "write_file", "input": {}}),
        ),
        delta(
            0,
            json!({"type": "input_json_delta", "partial_json": "{\"path\":\"a.txt\",\"content\":\"hel"}),
        ),
        block_stop(0),
        json!({"type": "message_delta", "delta": {"stop_reason": "max_tokens"}, "usage": {"output_tokens": 64000}}),
        json!({"type": "message_stop"}),
    ];
    let turn = turn(&events(&sse(&script)));
    assert_eq!(turn.stop, Some(StopReason::MaxTokens));
    assert_eq!(
        turn.tool_calls[0].arguments,
        "{\"path\":\"a.txt\",\"content\":\"hel"
    );
}

#[test]
fn usage_is_reported_in_the_classes_the_api_bills() {
    let script = [
        json!({"type": "message_start", "message": {"usage": {
            "input_tokens": 12,
            "cache_creation_input_tokens": 300,
            "cache_read_input_tokens": 9000,
            "cache_creation": {"ephemeral_5m_input_tokens": 300, "ephemeral_1h_input_tokens": 0},
            "output_tokens": 1,
            "service_tier": "standard",
        }}}),
        json!({"type": "message_delta", "delta": {"stop_reason": null}, "usage": {"output_tokens": 120}}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {
            "input_tokens": 12,
            "cache_creation_input_tokens": null,
            "cache_read_input_tokens": 9000,
            "output_tokens": 480,
            "output_tokens_details": {"thinking_tokens": 350},
        }}),
        json!({"type": "message_stop"}),
    ];
    let events = events(&sse(&script));
    assert_eq!(
        events[0],
        StreamEvent::Usage(Usage {
            input: 12,
            cached_input: 9000,
            cache_write: 300,
            output: 1,
            reasoning: 0,
        })
    );
    assert_eq!(
        turn(&events).usage,
        Some(Usage {
            input: 12,
            cached_input: 9000,
            cache_write: 300,
            output: 480,
            reasoning: 350,
        })
    );
}

#[test]
fn an_error_as_the_first_event_fails_the_stream_before_anything_is_delivered() {
    let (events, error) = decode(
        "event: error\ndata: {\"type\": \"error\", \"error\": {\"type\": \"overloaded_error\", \"message\": \"Overloaded\"}}\n\n",
    );
    assert_eq!(events, []);
    let error = error.unwrap();
    assert!(error.is_retryable());
    assert_eq!(error.status(), Some(529));
    assert_eq!(error.to_string(), "anthropic API error 529: Overloaded");
}

#[test]
fn an_error_before_any_output_leaves_the_response_retryable() {
    // `message_start` alone is not output: delivering its usage would be
    // the event that ends the client's retry window.
    let script = [
        message_start(),
        json!({"type": "ping"}),
        block_start(0, json!({"type": "text", "text": ""})),
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
    ];
    let (events, error) = decode(&sse(&script));
    assert_eq!(events, []);
    let error = error.unwrap();
    assert!(error.is_retryable());
    assert_eq!(error.status(), Some(529));

    // Nor is a response that ends right after it.
    assert_eq!(self::events(&sse(&[message_start()])), []);
}

#[test]
fn usage_arrives_with_the_first_piece_of_the_response_whatever_that_is() {
    let first_two = |rest: &[Value]| -> Vec<StreamEvent> {
        let mut script = vec![message_start()];
        script.extend_from_slice(rest);
        let mut events = events(&sse(&script));
        events.truncate(2);
        events
    };
    assert_eq!(
        first_two(&[block_start(0, json!({"type": "text", "text": "Hi"}))]),
        [usage(25, 1), StreamEvent::Text("Hi".into())]
    );
    assert_eq!(
        first_two(&[
            block_start(
                0,
                json!({"type": "thinking", "thinking": "", "signature": ""})
            ),
            delta(0, json!({"type": "thinking_delta", "thinking": "Hm."})),
        ]),
        [usage(25, 1), StreamEvent::Reasoning("Hm.".into())]
    );
    assert_eq!(
        first_two(&[block_start(
            0,
            json!({"type": "tool_use", "id": "toolu_1", "name": "probe", "input": {}}),
        )]),
        [
            usage(25, 1),
            StreamEvent::ToolCall(ToolCallDelta {
                index: Some(0),
                id: Some("toolu_1".into()),
                name: Some("probe".into()),
                arguments: String::new(),
            }),
        ]
    );
    // A response without content: the stop is its first piece.
    assert_eq!(
        first_two(&[
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}),
            json!({"type": "message_stop"}),
        ]),
        [usage(25, 1), StreamEvent::stop(StopReason::End)]
    );
}

#[test]
fn an_error_in_mid_stream_ends_it_and_keeps_what_arrived() {
    let mut script = vec![message_start()];
    script.extend(text_block(0, "Half an ans"));
    script.push(json!({"type": "error", "error": {"type": "api_error", "message": "Internal server error"}}));
    script.extend(message_end("end_turn"));
    let (events, error) = decode(&sse(&script));
    assert_eq!(error.unwrap().status(), Some(500));
    let turn = turn(&events);
    assert_eq!(turn.text, "Half an ans");
    assert_eq!(turn.stop, None);
    assert_eq!(turn.usage.unwrap().input, 25);
}

#[test]
fn events_blocks_and_deltas_of_unknown_types_are_skipped() {
    let mut script = vec![
        json!({"type": "ping"}),
        json!({"type": "future_event", "payload": {"anything": [1, 2, 3]}}),
        message_start(),
        block_start(
            0,
            json!({"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": {}}),
        ),
        delta(
            0,
            json!({"type": "input_json_delta", "partial_json": "{\"query\":\"x\"}"}),
        ),
        block_stop(0),
        block_start(
            1,
            json!({"type": "fallback", "from": {"model": "a"}, "to": {"model": "b"}}),
        ),
        block_stop(1),
        block_start(2, json!({"type": "text", "text": ""})),
        delta(
            2,
            json!({"type": "citations_delta", "citation": {"type": "char_location", "cited_text": "x"}}),
        ),
        delta(2, json!({"type": "text_delta", "text": "Answer."})),
        delta(2, json!({"type": "future_delta", "value": 1})),
        block_stop(2),
        delta(
            9,
            json!({"type": "text_delta", "text": "for a block that was never opened"}),
        ),
        block_stop(9),
    ];
    script.extend(message_end("end_turn"));
    assert_eq!(
        events(&sse(&script)),
        [
            usage(25, 1),
            StreamEvent::Text("Answer.".into()),
            usage(0, 40),
            StreamEvent::stop(StopReason::End),
        ]
    );
}

#[test]
fn a_call_without_arguments_and_a_call_delivered_whole_both_arrive() {
    let mut script = vec![
        message_start(),
        block_start(
            0,
            json!({"type": "tool_use", "id": "toolu_1", "name": "list_files", "input": {}}),
        ),
        delta(0, json!({"type": "input_json_delta", "partial_json": ""})),
        block_stop(0),
        block_start(
            1,
            json!({"type": "tool_use", "id": "toolu_2", "name": "read_file", "input": {"limit": 5, "path": "b.rs"}}),
        ),
        block_stop(1),
    ];
    script.extend(message_end("tool_use"));
    assert_eq!(
        turn(&events(&sse(&script))).tool_calls,
        [
            ToolCall::new("toolu_1", "list_files", "{}"),
            ToolCall::new("toolu_2", "read_file", r#"{"limit":5,"path":"b.rs"}"#),
        ]
    );
}

#[test]
fn input_that_came_with_the_block_survives_the_empty_first_delta() {
    let whole =
        |id: &str| json!({"type": "tool_use", "id": id, "name": "run", "input": {"command": "ls"}});
    let mut script = vec![
        message_start(),
        block_start(0, whole("toolu_1")),
        delta(0, json!({"type": "input_json_delta", "partial_json": ""})),
        block_stop(0),
        // Input that is streamed after all replaces the one announced.
        block_start(1, whole("toolu_2")),
        delta(1, json!({"type": "input_json_delta", "partial_json": ""})),
        delta(
            1,
            json!({"type": "input_json_delta", "partial_json": "{\"command\":"}),
        ),
        delta(
            1,
            json!({"type": "input_json_delta", "partial_json": "\"pwd\"}"}),
        ),
        block_stop(1),
    ];
    script.extend(message_end("tool_use"));
    assert_eq!(
        turn(&events(&sse(&script))).tool_calls,
        [
            ToolCall::new("toolu_1", "run", r#"{"command":"ls"}"#),
            ToolCall::new("toolu_2", "run", r#"{"command":"pwd"}"#),
        ]
    );
}

#[test]
fn a_thinking_block_that_lost_its_signature_is_not_kept() {
    let mut script = vec![
        message_start(),
        block_start(
            0,
            json!({"type": "thinking", "thinking": "", "signature": ""}),
        ),
        delta(0, json!({"type": "thinking_delta", "thinking": "Hm."})),
        block_stop(0),
    ];
    script.extend(text_block(1, "Answer."));
    script.extend(message_end("end_turn"));
    let turn = turn(&events(&sse(&script)));
    assert_eq!(turn.reasoning, "Hm.");
    assert_eq!(turn.provider_state, None);
}

#[test]
fn a_response_that_just_ends_has_no_stop_event() {
    let mut script = vec![message_start()];
    script.extend(text_block(0, "Half an ans"));
    let turn = turn(&events(&sse(&script)));
    assert_eq!(turn.text, "Half an ans");
    assert!(!turn.is_complete());
}

#[test]
fn a_response_cut_inside_an_event_is_cut_off_and_not_unreadable() {
    let mut script = vec![message_start()];
    script.extend(text_block(0, "Half"));
    let whole = sse(&script);
    let cut = format!(
        "{whole}event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":1,\"delta\":{{\"type\":\"text_del"
    );
    let (events, error) = decode(&cut);
    assert_eq!(error, None);
    let turn = turn(&events);
    assert_eq!(turn.text, "Half");
    assert!(!turn.is_complete());

    // Cut inside the closing event, the answer is whole.
    script.push(message_end("end_turn")[0].clone());
    let cut = format!(
        "{}event: message_stop\ndata: {{\"type\":\"mess",
        sse(&script)
    );
    let events = self::events(&cut);
    assert_eq!(events.last(), Some(&StreamEvent::stop(StopReason::End)));

    // An event the server did finish is held to the format.
    let (_, error) = decode(&format!(
        "{whole}data: {{\"type\":\"content_block_delta\",\"index\":1,\"delta\":{{\"type\":\"text_del\n\n"
    ));
    assert_eq!(error.unwrap().kind(), "decode");
}

#[test]
fn an_event_the_server_did_not_terminate_is_still_read() {
    let mut script = vec![message_start()];
    script.extend(text_block(0, "Done."));
    script.extend(message_end("end_turn"));
    let body = sse(&script);
    let events = events(body.trim_end());
    assert_eq!(events.last(), Some(&StreamEvent::stop(StopReason::End)));
}

#[test]
fn a_stop_reason_counts_even_when_the_closing_event_is_missing() {
    let mut script = vec![message_start()];
    script.extend(text_block(0, "Done."));
    script.push(message_end("end_turn")[0].clone());
    let events = events(&sse(&script));
    assert_eq!(events.last(), Some(&StreamEvent::stop(StopReason::End)));
}

#[test]
fn nothing_after_the_closing_event_is_read() {
    let mut script = vec![message_start()];
    script.extend(message_end("end_turn"));
    script.extend(text_block(0, "late"));
    script.extend(message_end("max_tokens"));
    assert_eq!(
        events(&sse(&script)),
        [
            usage(25, 1),
            usage(0, 40),
            StreamEvent::stop(StopReason::End)
        ]
    );
}

#[test]
fn an_event_that_is_not_json_is_a_decoding_error() {
    let (events, error) = decode("event: message_start\ndata: <html>upstream timeout</html>\n\n");
    assert_eq!(events, []);
    let error = error.unwrap();
    assert_eq!(error.kind(), "decode");
    assert!(
        error
            .to_string()
            .starts_with("cannot read the anthropic stream event: "),
        "{error}"
    );
}
