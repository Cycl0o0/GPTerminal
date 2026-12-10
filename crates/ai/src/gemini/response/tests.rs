use gpterminal_core::settings::ProviderKind;
use serde_json::json;

use super::*;
use crate::error::ApiError;
use crate::turn::TurnBuilder;

/// Feeds chunks to a fresh reader and returns the events and the ending.
fn read_all(chunks: &[Value]) -> (Vec<StreamEvent>, Option<Finish>) {
    let mut reader = Reader::default();
    let mut events = Vec::new();
    let mut finish = None;
    for chunk in chunks {
        assert_eq!(finish, None, "a chunk after the one that finished");
        finish = reader.read(&chunk.to_string(), &mut events).unwrap();
    }
    (events, finish)
}

fn stop(reason: StopReason, detail: Option<&str>) -> Option<Finish> {
    Some(Finish::Stop {
        reason,
        detail: detail.map(str::to_owned),
    })
}

fn finish_of(candidate: Value) -> Option<Finish> {
    read_all(&[json!({"candidates": [candidate]})]).1
}

#[test]
fn text_fragments_become_text_and_the_documented_last_chunk_ends_the_answer() {
    // The last chunk is the example Google's documentation gives.
    let (events, finish) = read_all(&[
        json!({"candidates": [{"content": {"parts": [{"text": "She opened the box."}], "role": "model"}, "index": 0}]}),
        json!({
            "candidates": [{
                "content": {"parts": [{"text": " At the bottom was a note in her own handwriting: \"Don't forget to bring it back.\""}], "role": "model"},
                "finishReason": "STOP",
                "index": 0
            }],
            "modelVersion": "gemini-3.8-flash",
            "responseId": "7xH5aO2bKoGqz7IPv9fx-AQ",
            "usageMetadata": {
                "candidatesTokenCount": 62,
                "promptTokenCount": 8,
                "promptTokensDetails": [{"modality": "TEXT", "tokenCount": 8}],
                "thoughtsTokenCount": 398,
                "totalTokenCount": 468
            }
        }),
    ]);
    assert_eq!(
        events,
        [
            StreamEvent::Text("She opened the box.".to_owned()),
            StreamEvent::Text(
                " At the bottom was a note in her own handwriting: \"Don't forget to bring it back.\""
                    .to_owned()
            ),
            // Thinking is billed as output and is not inside the
            // candidates count, which 3.x reported alone.
            StreamEvent::Usage(Usage {
                input: 8,
                cached_input: 0,
                cache_write: 0,
                output: 460,
                reasoning: 398,
            }),
        ]
    );
    assert_eq!(finish, stop(StopReason::End, None));
}

#[test]
fn a_thought_summary_is_reasoning_and_never_part_of_the_answer() {
    let (events, _) = read_all(&[json!({"candidates": [{"content": {"parts": [
        {"text": "Weighing two readings of the question.", "thought": true},
        {"text": "It is 42."}
    ]}}]})]);
    assert_eq!(
        events,
        [
            StreamEvent::Reasoning("Weighing two readings of the question.".to_owned()),
            StreamEvent::Text("It is 42.".to_owned()),
        ]
    );
}

#[test]
fn function_calls_arrive_whole_with_their_ids_and_the_state_to_replay_them() {
    let (events, finish) = read_all(&[json!({"candidates": [{
        "content": {"role": "model", "parts": [
            {"functionCall": {"id": "8f2b1a3c", "name": "run_command", "args": {"command": "ls"}}, "thoughtSignature": "<Signature A>"},
            {"functionCall": {"id": "9a0c4d2e", "name": "read_file", "args": {"path": "a.txt"}}}
        ]},
        "finishReason": "STOP"
    }]})]);
    assert_eq!(
        events,
        [
            StreamEvent::ToolCall(ToolCallDelta {
                index: Some(0),
                id: Some("8f2b1a3c".to_owned()),
                name: Some("run_command".to_owned()),
                arguments: r#"{"command":"ls"}"#.to_owned(),
            }),
            StreamEvent::ToolCall(ToolCallDelta {
                index: Some(1),
                id: Some("9a0c4d2e".to_owned()),
                name: Some("read_file".to_owned()),
                arguments: r#"{"path":"a.txt"}"#.to_owned(),
            }),
            StreamEvent::ProviderState(json!({"parts": [
                {"call": {"id": "8f2b1a3c", "signature": "<Signature A>"}},
                {"call": {"id": "9a0c4d2e"}}
            ]})),
        ]
    );
    // There is no finish reason for tool calls; the calls are the signal.
    assert_eq!(finish, stop(StopReason::End, None));
}

#[test]
fn calls_in_later_chunks_keep_counting_and_calls_without_ids_stay_apart() {
    let call = |name: &str| json!({"candidates": [{"content": {"parts": [{"functionCall": {"name": name, "args": {}}}]}}]});
    let (events, _) = read_all(&[call("first"), call("second")]);

    let mut turn = TurnBuilder::new();
    events.iter().for_each(|event| turn.push(event));
    let turn = turn.finish();
    let names: Vec<&str> = turn
        .tool_calls
        .iter()
        .map(|call| call.name.as_str())
        .collect();
    assert_eq!(names, ["first", "second"]);
    assert_ne!(turn.tool_calls[0].id, turn.tool_calls[1].id);
    assert_eq!(
        turn.provider_state,
        Some(json!({"parts": [{"call": {}}, {"call": {}}]})),
        "no id is recorded for a call Gemini gave none"
    );
}

#[test]
fn a_call_without_arguments_or_without_a_name() {
    let (events, _) = read_all(&[json!({"candidates": [{"content": {"parts": [
        {"functionCall": {"id": "a", "name": "status"}},
        {"functionCall": {"id": "b", "name": "", "args": {"x": 1}}}
    ]}}]})]);
    assert_eq!(
        events,
        [
            StreamEvent::ToolCall(ToolCallDelta {
                index: Some(0),
                id: Some("a".to_owned()),
                name: Some("status".to_owned()),
                arguments: String::new(),
            }),
            // The nameless call is neither announced nor recorded.
            StreamEvent::ProviderState(json!({"parts": [{"call": {"id": "a"}}]})),
        ]
    );
}

#[test]
fn a_text_signature_is_recorded_on_the_part_it_came_with() {
    // In a stream the signature of a text answer comes on a last part
    // whose text is empty.
    let (events, _) = read_all(&[
        json!({"candidates": [{"content": {"parts": [{"text": "Hello"}]}}]}),
        json!({"candidates": [{"content": {"parts": [{"text": " wörld"}]}}]}),
        json!({"candidates": [{"content": {"parts": [{"text": "", "thoughtSignature": "<Signature B>"}]}, "finishReason": "STOP"}]}),
    ]);
    assert_eq!(
        events,
        [
            StreamEvent::Text("Hello".to_owned()),
            StreamEvent::Text(" wörld".to_owned()),
            StreamEvent::ProviderState(json!({"parts": [
                {"text": {"bytes": 12}},
                {"text": {"bytes": 0, "signature": "<Signature B>"}}
            ]})),
        ]
    );
}

#[test]
fn a_signature_that_comes_without_any_text_field_is_kept_too() {
    let (events, _) = read_all(&[
        json!({"candidates": [{"content": {"parts": [{"text": "Done."}]}}]}),
        json!({"candidates": [{"content": {"parts": [{"thoughtSignature": "<Signature B>"}]}, "finishReason": "STOP"}]}),
    ]);
    assert_eq!(
        events,
        [
            StreamEvent::Text("Done.".to_owned()),
            StreamEvent::ProviderState(json!({"parts": [
                {"text": {"bytes": 5}},
                {"text": {"bytes": 0, "signature": "<Signature B>"}}
            ]})),
        ]
    );
}

#[test]
fn a_signature_on_a_thought_summary_is_not_recorded() {
    let (events, _) = read_all(&[json!({"candidates": [{"content": {"parts": [
        {"text": "Considering.", "thought": true, "thoughtSignature": "<Signature T>"},
        {"text": "Done."}
    ]}, "finishReason": "STOP"}]})]);
    assert_eq!(
        events,
        [
            StreamEvent::Reasoning("Considering.".to_owned()),
            StreamEvent::Text("Done.".to_owned()),
        ]
    );
}

#[test]
fn a_plain_text_answer_needs_no_state() {
    let (events, _) = read_all(&[
        json!({"candidates": [{"content": {"parts": [{"text": "Hello"}]}}]}),
        json!({"candidates": [{"content": {"parts": [{"text": " world"}]}, "finishReason": "STOP"}]}),
    ]);
    assert!(
        events
            .iter()
            .all(|event| matches!(event, StreamEvent::Text(_))),
        "{events:?}"
    );
}

#[test]
fn the_state_is_sent_again_whenever_the_layout_grows() {
    // A turn cancelled between two chunks is stored with the last state it
    // was sent, which must describe the text and calls delivered so far.
    let mut reader = Reader::default();
    let mut events = Vec::new();
    for chunk in [
        json!({"candidates": [{"content": {"parts": [{"text": "One."}]}}]}),
        json!({"candidates": [{"content": {"parts": [{"functionCall": {"id": "a", "name": "f", "args": {}}, "thoughtSignature": "s"}]}}]}),
        json!({"candidates": [{"content": {"parts": [{"text": "Two."}]}}]}),
        json!({"usageMetadata": {"promptTokenCount": 5}}),
    ] {
        reader.read(&chunk.to_string(), &mut events).unwrap();
    }
    let states: Vec<&Value> = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::ProviderState(state) => Some(state),
            _ => None,
        })
        .collect();
    assert_eq!(
        states,
        [
            &json!({"parts": [{"text": {"bytes": 4}}, {"call": {"id": "a", "signature": "s"}}]}),
            &json!({"parts": [{"text": {"bytes": 4}}, {"call": {"id": "a", "signature": "s"}}, {"text": {"bytes": 4}}]}),
        ]
    );
}

#[test]
fn nothing_is_reported_before_the_answer_itself_begins() {
    // A provider's first event ends the window in which the client may
    // still retry the request, so bookkeeping alone must not be one.
    let mut reader = Reader::default();
    let mut events = Vec::new();
    for chunk in [
        json!({"usageMetadata": {"promptTokenCount": 9}}),
        json!({"candidates": [{"content": {"parts": [{"text": "", "thoughtSignature": "<Signature B>"}]}}]}),
    ] {
        reader.read(&chunk.to_string(), &mut events).unwrap();
    }
    assert_eq!(events, []);
    // Not even for an answer that fails here: the failure has to be the
    // first thing the caller sees.
    assert_eq!(reader.unreported_usage(), None);

    let first_text = json!({"candidates": [{"content": {"parts": [{"text": "Hi"}]}}]});
    reader.read(&first_text.to_string(), &mut events).unwrap();
    assert_eq!(
        events,
        [
            StreamEvent::Text("Hi".to_owned()),
            StreamEvent::ProviderState(json!({"parts": [
                {"text": {"bytes": 0, "signature": "<Signature B>"}},
                {"text": {"bytes": 2}}
            ]})),
        ]
    );
    assert_eq!(
        reader.unreported_usage(),
        Some(StreamEvent::Usage(Usage {
            input: 9,
            ..Usage::default()
        }))
    );
}

#[test]
fn usage_is_split_into_the_billed_classes() {
    let (events, _) = read_all(&[json!({
        "candidates": [{"content": {"parts": [{"text": "ok"}]}, "finishReason": "STOP"}],
        "usageMetadata": {
            "promptTokenCount": 1000,
            "cachedContentTokenCount": 600,
            "toolUsePromptTokenCount": 25,
            "candidatesTokenCount": 40,
            "thoughtsTokenCount": 10,
            "totalTokenCount": 1075
        }
    })]);
    assert_eq!(
        events,
        [
            StreamEvent::Text("ok".to_owned()),
            StreamEvent::Usage(Usage {
                input: 425,
                cached_input: 600,
                cache_write: 0,
                output: 50,
                reasoning: 10,
            }),
        ]
    );
}

#[test]
fn usage_is_reported_when_a_hop_ends_and_added_up_over_hops() {
    let chunk = |prompt: u64, candidates: u64, finish: Option<&str>| {
        json!({
            "candidates": [{
                "content": {"parts": [{"text": "more"}]},
                "finishReason": finish,
                "continuationToken": "token"
            }],
            "usageMetadata": {"promptTokenCount": prompt, "candidatesTokenCount": candidates}
        })
        .to_string()
    };
    let mut reader = Reader::default();
    let mut events = Vec::new();
    reader.read(&chunk(100, 10, None), &mut events).unwrap();
    reader.read(&chunk(100, 20, None), &mut events).unwrap();
    let finish = reader
        .read(&chunk(100, 30, Some("CONTINUATION")), &mut events)
        .unwrap();
    assert_eq!(finish, Some(Finish::Continue("token".to_owned())));
    // A continuation hop is a request of its own, billed on top.
    reader.start_hop();
    reader.read(&chunk(140, 2, None), &mut events).unwrap();
    reader
        .read(&chunk(140, 5, Some("STOP")), &mut events)
        .unwrap();

    let reported: Vec<(u64, u64)> = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::Usage(usage) => Some((usage.input, usage.output)),
            _ => None,
        })
        .collect();
    assert_eq!(reported, [(100, 30), (240, 35)]);
    assert_eq!(reader.unreported_usage(), None);
}

#[test]
fn a_cached_count_that_arrives_late_does_not_inflate_the_prompt() {
    // The receiver keeps the largest value it saw of each class. Reported
    // chunk by chunk, the first chunk's 1,000 uncached tokens would stay
    // beside the 800 cached ones the last chunk moves out of them.
    let (events, _) = read_all(&[
        json!({
            "candidates": [{"content": {"parts": [{"text": "Hi"}]}}],
            "usageMetadata": {"promptTokenCount": 1000}
        }),
        json!({
            "candidates": [{"content": {"parts": [{"text": "."}]}, "finishReason": "STOP"}],
            "usageMetadata": {"promptTokenCount": 1000, "cachedContentTokenCount": 800, "candidatesTokenCount": 5}
        }),
    ]);
    let mut turn = TurnBuilder::new();
    events.iter().for_each(|event| turn.push(event));
    assert_eq!(
        turn.finish().usage,
        Some(Usage {
            input: 200,
            cached_input: 800,
            cache_write: 0,
            output: 5,
            reasoning: 0,
        })
    );
}

#[test]
fn an_answer_that_ends_without_a_finish_reason_still_has_its_usage() {
    let mut reader = Reader::default();
    let mut events = Vec::new();
    let chunk = json!({
        "candidates": [{"content": {"parts": [{"text": "The first half"}]}}],
        "usageMetadata": {"promptTokenCount": 12, "candidatesTokenCount": 3}
    });
    reader.read(&chunk.to_string(), &mut events).unwrap();
    assert_eq!(events, [StreamEvent::Text("The first half".to_owned())]);

    let usage = StreamEvent::Usage(Usage {
        input: 12,
        output: 3,
        ..Usage::default()
    });
    assert_eq!(reader.unreported_usage(), Some(usage));
    assert_eq!(reader.unreported_usage(), None, "it is handed out once");
}

#[test]
fn an_answer_cut_at_the_token_limit_says_so_without_adding_text() {
    // 3.x appended an English notice to the model's text, which was then
    // stored and replayed as if the model had written it.
    let (events, finish) = read_all(&[json!({"candidates": [{
        "content": {"parts": [{"text": "The first half of the ans"}]},
        "finishReason": "MAX_TOKENS",
        "continuationToken": "unused"
    }]})]);
    assert_eq!(
        events,
        [StreamEvent::Text("The first half of the ans".to_owned())]
    );
    assert_eq!(finish, stop(StopReason::MaxTokens, None));
}

#[test]
fn a_hop_that_reached_the_request_limit_asks_to_be_continued() {
    assert_eq!(
        finish_of(json!({"finishReason": "CONTINUATION", "continuationToken": "token-1"})),
        Some(Finish::Continue("token-1".to_owned()))
    );
    // Without a token there is nothing to continue with.
    assert_eq!(
        finish_of(json!({"finishReason": "CONTINUATION"})),
        stop(StopReason::MaxTokens, Some("CONTINUATION"))
    );
    assert_eq!(
        Finish::Continue("token-1".to_owned()).into_stop(),
        StreamEvent::Stop {
            reason: StopReason::MaxTokens,
            detail: Some("CONTINUATION".to_owned()),
        }
    );
}

#[test]
fn policy_stops_are_filtered_and_keep_the_api_s_word() {
    for reason in [
        "SAFETY",
        "RECITATION",
        "LANGUAGE",
        "BLOCKLIST",
        "PROHIBITED_CONTENT",
        "SPII",
        "ESCALATION",
        "PUP_LIMITED_DISABLED",
    ] {
        assert_eq!(
            finish_of(json!({"finishReason": reason})),
            stop(StopReason::Filtered, Some(reason))
        );
    }
    assert_eq!(
        finish_of(
            json!({"finishReason": "SAFETY", "finishMessage": "Blocked for dangerous content."})
        ),
        stop(
            StopReason::Filtered,
            Some("SAFETY: Blocked for dangerous content.")
        )
    );
}

#[test]
fn other_endings_are_reported_with_their_reason() {
    for reason in [
        "MALFORMED_FUNCTION_CALL",
        "UNEXPECTED_TOOL_CALL",
        "TOO_MANY_TOOL_CALLS",
        "MISSING_THOUGHT_SIGNATURE",
        "MALFORMED_RESPONSE",
        "OTHER",
        "NO_IMAGE",
        "A_REASON_ADDED_LATER",
    ] {
        assert_eq!(
            finish_of(json!({"finishReason": reason})),
            stop(StopReason::Other, Some(reason))
        );
    }
    assert_eq!(
        finish_of(json!({
            "finishReason": "MALFORMED_FUNCTION_CALL",
            "finishMessage": "Malformed function call: run_command(command="
        })),
        stop(
            StopReason::Other,
            Some("MALFORMED_FUNCTION_CALL: Malformed function call: run_command(command=")
        )
    );
}

#[test]
fn a_chunk_without_a_finish_reason_does_not_end_the_answer() {
    assert_eq!(
        finish_of(json!({"content": {"parts": [{"text": "a"}]}})),
        None
    );
    assert_eq!(finish_of(json!({"finishReason": ""})), None);
}

#[test]
fn a_blocked_prompt_is_a_filtered_stop() {
    let (events, finish) = read_all(&[json!({
        "promptFeedback": {"blockReason": "SAFETY"},
        "usageMetadata": {"promptTokenCount": 12}
    })]);
    assert_eq!(
        events,
        [StreamEvent::Usage(Usage {
            input: 12,
            ..Usage::default()
        })]
    );
    assert_eq!(
        finish,
        stop(StopReason::Filtered, Some("prompt blocked: SAFETY"))
    );

    let (_, finish) = read_all(&[json!({"promptFeedback": {
        "blockReason": "BLOCKLIST",
        "blockReasonMessage": "The prompt contains a blocked term."
    }})]);
    assert_eq!(
        finish,
        stop(
            StopReason::Filtered,
            Some("prompt blocked: BLOCKLIST: The prompt contains a blocked term.")
        )
    );
}

#[test]
fn an_error_inside_the_stream_fails_it_with_the_status_it_stands_for() {
    let chunk = json!({"error": {"code": 503, "message": "The model is overloaded. Please try again later.", "status": "UNAVAILABLE"}});
    let mut events = Vec::new();
    let error = Reader::default()
        .read(&chunk.to_string(), &mut events)
        .unwrap_err();
    assert_eq!(
        error,
        AiError::Api(
            ApiError::new(
                ProviderKind::Gemini,
                503,
                "The model is overloaded. Please try again later."
            )
            .with_code("UNAVAILABLE")
        )
    );
    assert!(error.is_retryable());
    assert!(events.is_empty());
}

#[test]
fn an_event_the_response_ended_in_is_a_lost_connection() {
    // A body delimited by the close of the connection carries no length to
    // miss, so a cut shows only here. It is the failure a broken connection
    // is, and can be retried like one.
    let mut events = Vec::new();
    let error = Reader::default()
        .read(
            r#"{"candidates": [{"content": {"parts": [{"text": "Hel"#,
            &mut events,
        )
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "network error: the response ended in the middle of an event"
    );
    assert!(error.is_retryable());
}

#[test]
fn an_event_without_data_says_nothing() {
    let mut reader = Reader::default();
    let mut events = Vec::new();
    for data in ["", " "] {
        assert_eq!(reader.read(data, &mut events), Ok(None));
    }
    assert_eq!(events, []);
}

#[test]
fn what_the_api_says_about_a_stop_is_made_safe_to_show() {
    let finish = finish_of(json!({
        "finishReason": "MALFORMED_FUNCTION_CALL",
        "finishMessage": format!("\u{1b}[2Jrun_command(\ncommand={}", "x".repeat(2_000))
    }));
    let Some(Finish::Stop {
        detail: Some(detail),
        ..
    }) = finish
    else {
        panic!("expected a stop with a detail, got {finish:?}");
    };
    assert!(
        detail.starts_with("MALFORMED_FUNCTION_CALL:  [2Jrun_command( command=xxx"),
        "{detail}"
    );
    assert_eq!(detail.chars().count(), 1_003);
    assert!(detail.ends_with("x..."));
}

#[test]
fn a_chunk_that_is_not_json_is_a_decoding_error() {
    let mut events = Vec::new();
    let error = Reader::default()
        .read("<html>Bad Gateway</html>", &mut events)
        .unwrap_err();
    assert_eq!(error.kind(), "decode");
    assert!(
        error
            .to_string()
            .starts_with("cannot read the gemini stream event: "),
        "{error}"
    );
}

#[test]
fn a_decoding_error_does_not_quote_the_chunk_at_length() {
    let chunk = json!({"candidates": "x".repeat(50_000)});
    let error = Reader::default()
        .read(&chunk.to_string(), &mut Vec::new())
        .unwrap_err();
    let message = error.to_string();
    assert!(
        message.starts_with("cannot read the gemini stream event: invalid type: string \"xxx"),
        "{message}"
    );
    assert!(message.len() < 1_100, "{} bytes", message.len());
}

#[test]
fn parts_of_other_kinds_are_passed_over() {
    let (events, finish) = read_all(&[json!({"candidates": [{
        "content": {"parts": [
            {"executableCode": {"language": "PYTHON", "code": "print(1)"}},
            {"inlineData": {"mimeType": "image/png", "data": "AAAA"}},
            {"text": "Done."}
        ]},
        "finishReason": "STOP",
        "safetyRatings": [{"category": "HARM_CATEGORY_HARASSMENT", "probability": "NEGLIGIBLE"}]
    }]})]);
    assert_eq!(events, [StreamEvent::Text("Done.".to_owned())]);
    assert_eq!(finish, stop(StopReason::End, None));
}
