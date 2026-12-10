use serde_json::json;

use super::*;

fn fragment(
    index: Option<usize>,
    id: Option<&str>,
    name: Option<&str>,
    arguments: &str,
) -> StreamEvent {
    StreamEvent::ToolCall(ToolCallDelta {
        index,
        id: id.map(str::to_owned),
        name: name.map(str::to_owned),
        arguments: arguments.to_owned(),
    })
}

fn fold(events: &[StreamEvent]) -> Turn {
    let mut builder = TurnBuilder::new();
    for event in events {
        builder.push(event);
    }
    builder.finish()
}

fn call(id: &str, name: &str, arguments: &str) -> ToolCall {
    ToolCall::new(id, name, arguments)
}

#[test]
fn indexed_fragments_build_one_call() {
    // The Chat Completions example of `research/providers.md` 3.3.
    let turn = fold(&[
        fragment(Some(0), Some("call_abc123"), Some("run_command"), ""),
        fragment(Some(0), None, None, "{\"comm"),
        fragment(Some(0), None, None, "and\":\"ls\"}"),
        StreamEvent::stop(StopReason::ToolUse),
    ]);
    assert_eq!(
        turn.tool_calls,
        [call("call_abc123", "run_command", r#"{"command":"ls"}"#)]
    );
    assert_eq!(turn.stop, Some(StopReason::ToolUse));
}

#[test]
fn interleaved_indexed_fragments_stay_with_their_call_and_come_out_in_index_order() {
    let turn = fold(&[
        fragment(Some(2), Some("toolu_B"), Some("read_file"), ""),
        fragment(Some(1), Some("toolu_A"), Some("glob"), ""),
        fragment(Some(2), None, None, "{\"path\":"),
        fragment(Some(1), None, None, "{\"pattern\":\"*.rs\"}"),
        fragment(Some(2), None, None, "\"a.rs\"}"),
    ]);
    assert_eq!(
        turn.tool_calls,
        [
            call("toolu_A", "glob", r#"{"pattern":"*.rs"}"#),
            call("toolu_B", "read_file", r#"{"path":"a.rs"}"#),
        ]
    );
}

#[test]
fn fragments_without_an_index_start_a_new_call_at_each_new_id() {
    // 3.3 keyed these by their position in the chunk, which is always 0: the
    // two calls became one with the arguments `{"a":1}{"b":2}`.
    let turn = fold(&[
        fragment(None, Some("call_1"), Some("first"), "{\"a\":"),
        fragment(None, None, None, "1}"),
        fragment(None, Some("call_2"), Some("second"), "{\"b\":2}"),
    ]);
    assert_eq!(
        turn.tool_calls,
        [
            call("call_1", "first", r#"{"a":1}"#),
            call("call_2", "second", r#"{"b":2}"#),
        ]
    );
}

#[test]
fn a_repeated_id_without_an_index_continues_the_same_call() {
    let turn = fold(&[
        fragment(None, Some("call_1"), Some("first"), "{\"a\":"),
        fragment(None, Some("call_1"), None, "1}"),
    ]);
    assert_eq!(turn.tool_calls, [call("call_1", "first", r#"{"a":1}"#)]);
}

#[test]
fn a_fragment_without_index_or_id_continues_the_call_before_it() {
    let turn = fold(&[
        fragment(Some(0), Some("call_1"), Some("first"), "{\"a\":"),
        fragment(None, None, None, "1"),
        fragment(None, Some(""), None, "}"),
    ]);
    assert_eq!(turn.tool_calls, [call("call_1", "first", r#"{"a":1}"#)]);
}

#[test]
fn a_server_that_reuses_one_index_for_every_call_still_gets_separate_calls() {
    let turn = fold(&[
        fragment(Some(0), Some("call_1"), Some("first"), "{\"a\":1}"),
        fragment(Some(0), Some("call_2"), Some("second"), "{\"b\":"),
        fragment(Some(0), None, None, "2}"),
    ]);
    assert_eq!(
        turn.tool_calls,
        [
            call("call_1", "first", r#"{"a":1}"#),
            call("call_2", "second", r#"{"b":2}"#),
        ]
    );
}

#[test]
fn whole_calls_without_ids_are_kept_apart_by_their_index() {
    let first = ToolCall::new("", "list_directory", r#"{"path":"."}"#);
    let second = ToolCall::new("", "list_directory", r#"{"path":"src"}"#);
    let turn = fold(&[
        StreamEvent::ToolCall(ToolCallDelta::whole(0, &first)),
        StreamEvent::ToolCall(ToolCallDelta::whole(1, &second)),
    ]);
    assert_eq!(turn.tool_calls.len(), 2);
    assert_eq!(turn.tool_calls[0].arguments, r#"{"path":"."}"#);
    assert_eq!(turn.tool_calls[1].arguments, r#"{"path":"src"}"#);
}

#[test]
fn missing_ids_are_made_up_and_do_not_repeat() {
    let events = [
        fragment(Some(0), None, Some("glob"), "{}"),
        fragment(Some(1), Some(""), Some("glob"), "{}"),
        fragment(Some(2), Some("call_real"), Some("glob"), "{}"),
    ];
    let turn = fold(&events);
    let ids: Vec<&str> = turn
        .tool_calls
        .iter()
        .map(|call| call.id.as_str())
        .collect();
    assert_eq!(ids[2], "call_real");
    for id in &ids[..2] {
        assert!(id.starts_with("call_"), "{id}");
        assert!(
            id.len() <= 40 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
            "{id} must be acceptable to every provider"
        );
    }
    assert_ne!(ids[0], ids[1]);

    // The next round of the same conversation gets different ids, so a tool
    // result can never be matched to an earlier round's call.
    let again = fold(&events);
    assert_ne!(again.tool_calls[0].id, turn.tool_calls[0].id);
    assert_ne!(again.tool_calls[1].id, turn.tool_calls[1].id);
}

#[test]
fn empty_arguments_mean_an_empty_object() {
    // Anthropic's first `input_json_delta` is the empty string, and a tool
    // without parameters never gets another.
    let turn = fold(&[
        fragment(Some(1), Some("toolu_1"), Some("list_directory"), ""),
        fragment(Some(1), None, None, ""),
        fragment(Some(2), Some("toolu_2"), Some("git_status"), " \n"),
    ]);
    assert_eq!(
        turn.tool_calls,
        [
            call("toolu_1", "list_directory", "{}"),
            call("toolu_2", "git_status", "{}"),
        ]
    );
    assert_eq!(turn.tool_calls[0].parsed_arguments().unwrap(), json!({}));
}

#[test]
fn a_fragment_that_names_nothing_is_not_a_call() {
    let turn = fold(&[
        fragment(Some(0), Some("call_1"), None, ""),
        StreamEvent::stop(StopReason::ToolUse),
    ]);
    assert_eq!(turn.tool_calls, []);
    // With nothing to run, the turn is over rather than waiting for results.
    assert_eq!(turn.stop, Some(StopReason::End));
}

#[test]
fn text_and_reasoning_accumulate_separately_when_interleaved() {
    let turn = fold(&[
        StreamEvent::Reasoning("The user wants ".into()),
        StreamEvent::Text("Let me ".into()),
        StreamEvent::Reasoning("a listing.".into()),
        StreamEvent::Text("look.".into()),
        fragment(Some(0), Some("call_1"), Some("list_directory"), "{}"),
        StreamEvent::Text(" One moment.".into()),
        StreamEvent::stop(StopReason::ToolUse),
    ]);
    assert_eq!(turn.text, "Let me look. One moment.");
    assert_eq!(turn.reasoning, "The user wants a listing.");
    assert_eq!(turn.tool_calls.len(), 1);
    assert!(!turn.is_empty());
}

#[test]
fn the_stop_reason_and_its_detail_reach_the_caller() {
    let turn = fold(&[
        StreamEvent::Text("I can't".into()),
        StreamEvent::Stop {
            reason: StopReason::Refusal,
            detail: Some("cyber".into()),
        },
    ]);
    assert_eq!(turn.stop, Some(StopReason::Refusal));
    assert_eq!(turn.stop_detail.as_deref(), Some("cyber"));
    assert!(turn.is_complete());

    for reason in [
        StopReason::End,
        StopReason::MaxTokens,
        StopReason::Filtered,
        StopReason::Other,
    ] {
        let turn = fold(&[StreamEvent::Text("x".into()), StreamEvent::stop(reason)]);
        assert_eq!(turn.stop, Some(reason));
        assert_eq!(turn.stop_detail, None);
    }
}

#[test]
fn a_plain_finish_with_tool_calls_is_a_tool_use_stop() {
    // Gemini and the Responses API have no stop reason for tool calls.
    let turn = fold(&[
        fragment(Some(0), Some("call_1"), Some("glob"), "{}"),
        StreamEvent::stop(StopReason::End),
    ]);
    assert_eq!(turn.stop, Some(StopReason::ToolUse));
}

#[test]
fn a_truncated_turn_keeps_its_reason_and_the_partial_call() {
    let turn = fold(&[
        fragment(
            Some(0),
            Some("call_1"),
            Some("write_file"),
            "{\"path\":\"a\",\"content\":\"abc",
        ),
        StreamEvent::stop(StopReason::MaxTokens),
    ]);
    // Not `tool_use`: the caller must not run a call that was cut off.
    assert_eq!(turn.stop, Some(StopReason::MaxTokens));
    assert_eq!(
        turn.tool_calls,
        [call(
            "call_1",
            "write_file",
            r#"{"path":"a","content":"abc"#
        )]
    );
    assert!(turn.tool_calls[0].parsed_arguments().is_err());
}

#[test]
fn a_stream_that_ends_without_a_stop_event_is_not_complete() {
    let turn = fold(&[StreamEvent::Text("partial ans".into())]);
    assert_eq!(turn.stop, None);
    assert!(!turn.is_complete());
    assert_eq!(turn.text, "partial ans");

    let nothing = fold(&[]);
    assert!(nothing.is_empty());
    assert_eq!(nothing, Turn::default());
}

#[test]
fn usage_reports_are_merged() {
    // Anthropic: input classes at `message_start`, cumulative output after.
    let turn = fold(&[
        StreamEvent::Usage(Usage {
            input: 472,
            cached_input: 2048,
            cache_write: 0,
            output: 2,
            reasoning: 0,
        }),
        StreamEvent::Text("Okay".into()),
        StreamEvent::Usage(Usage {
            output: 40,
            ..Usage::default()
        }),
        StreamEvent::Usage(Usage {
            output: 89,
            reasoning: 31,
            ..Usage::default()
        }),
        StreamEvent::stop(StopReason::End),
    ]);
    assert_eq!(
        turn.usage,
        Some(Usage {
            input: 472,
            cached_input: 2048,
            cache_write: 0,
            output: 89,
            reasoning: 31,
        })
    );

    assert_eq!(fold(&[StreamEvent::Text("x".into())]).usage, None);
}

#[test]
fn the_latest_provider_state_replaces_the_earlier_one_and_is_tagged_on_the_message() {
    let turn = fold(&[
        StreamEvent::ProviderState(json!({"items": ["rs_1"]})),
        StreamEvent::Text("Checking.".into()),
        fragment(Some(1), Some("call_1"), Some("glob"), "{}"),
        StreamEvent::ProviderState(json!({"items": ["rs_1", "fc_1"]})),
        StreamEvent::stop(StopReason::End),
    ]);
    assert_eq!(
        turn.provider_state,
        Some(json!({"items": ["rs_1", "fc_1"]}))
    );

    let message = turn.into_message(ProviderKind::OpenAi);
    assert_eq!(message.role, crate::types::MessageRole::Assistant);
    assert_eq!(message.text(), "Checking.");
    assert_eq!(message.tool_calls, [call("call_1", "glob", "{}")]);
    assert_eq!(
        message.state_for(ProviderKind::OpenAi),
        Some(&json!({"items": ["rs_1", "fc_1"]}))
    );
    assert_eq!(message.state_for(ProviderKind::Anthropic), None);
}

#[test]
fn a_turn_without_provider_state_makes_a_plain_message() {
    let turn = fold(&[
        StreamEvent::Text("Done.".into()),
        StreamEvent::stop(StopReason::End),
    ]);
    assert_eq!(
        turn.into_message(ProviderKind::Gemini),
        Message::assistant("Done.")
    );
}

#[test]
fn the_tools_of_a_remote_agent_are_not_part_of_the_turn() {
    let turn = fold(&[
        StreamEvent::ServerToolStart {
            id: Some("t1".into()),
            name: "exec".into(),
            arguments: r#"{"command":"ls"}"#.into(),
        },
        StreamEvent::ServerToolResult {
            id: Some("t1".into()),
            name: "exec".into(),
            result: "file1\nfile2".into(),
        },
        StreamEvent::Text("Two files.".into()),
        StreamEvent::stop(StopReason::End),
    ]);
    assert_eq!(turn.tool_calls, []);
    assert_eq!(turn.text, "Two files.");
    assert_eq!(turn.stop, Some(StopReason::End));
}

#[test]
fn whole_calls_without_index_or_id_are_not_merged() {
    let turn = fold(&[
        fragment(None, None, Some("read_file"), r#"{"a":1}"#),
        fragment(None, None, Some("list_directory"), r#"{"b":2}"#),
    ]);
    let calls: Vec<(&str, &str)> = turn
        .tool_calls
        .iter()
        .map(|call| (call.name.as_str(), call.arguments.as_str()))
        .collect();
    assert_eq!(
        calls,
        [
            ("read_file", r#"{"a":1}"#),
            ("list_directory", r#"{"b":2}"#)
        ]
    );
    assert_ne!(turn.tool_calls[0].id, turn.tool_calls[1].id);
}

#[test]
fn whole_calls_that_all_claim_index_zero_and_have_no_id_are_not_merged() {
    // What a server produces that leaves out `tool_calls[].index`, when the
    // position in each one-call chunk is taken for it.
    let turn = fold(&[
        fragment(Some(0), None, Some("read_file"), r#"{"path":"a"}"#),
        fragment(Some(0), None, Some("read_file"), r#"{"path":"b"}"#),
    ]);
    let arguments: Vec<&str> = turn
        .tool_calls
        .iter()
        .map(|call| call.arguments.as_str())
        .collect();
    assert_eq!(arguments, [r#"{"path":"a"}"#, r#"{"path":"b"}"#]);
}

#[test]
fn calls_without_arguments_are_kept_apart_by_their_names() {
    let turn = fold(&[
        fragment(None, None, Some("git_status"), ""),
        fragment(None, None, Some("list_directory"), ""),
    ]);
    let names: Vec<&str> = turn
        .tool_calls
        .iter()
        .map(|call| call.name.as_str())
        .collect();
    assert_eq!(names, ["git_status", "list_directory"]);
}

#[test]
fn a_name_repeated_on_every_fragment_of_one_call_does_not_split_it() {
    let turn = fold(&[
        fragment(None, None, Some("read_file"), ""),
        fragment(None, None, Some("read_file"), r#"{"pa"#),
        fragment(None, None, Some("read_file"), r#"th":"a"}"#),
    ]);
    assert_eq!(turn.tool_calls.len(), 1);
    assert_eq!(turn.tool_calls[0].name, "read_file");
    assert_eq!(turn.tool_calls[0].arguments, r#"{"path":"a"}"#);
}

#[test]
fn interleaved_fragments_tagged_with_their_id_return_to_their_call() {
    let turn = fold(&[
        fragment(None, Some("a"), Some("read_file"), r#"{"n":"#),
        fragment(None, Some("b"), Some("list_directory"), r#"{"m":"#),
        fragment(None, Some("a"), None, "1}"),
        fragment(None, Some("b"), None, "2}"),
    ]);
    assert_eq!(
        turn.tool_calls,
        [
            call("a", "read_file", r#"{"n":1}"#),
            call("b", "list_directory", r#"{"m":2}"#),
        ]
    );
}
