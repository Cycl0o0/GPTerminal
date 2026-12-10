use std::sync::Arc;

use gpterminal_ai::fake::{FakeProvider, Reply};
use gpterminal_ai::{ApiError, MessageRole, Provider, ToolCallDelta};
use gpterminal_core::settings::Settings;
use serde_json::json;

use super::*;
use crate::events::testing::{FakeToolbox, Recorder, client, clock, settings, settings_from, tool};

/// One turn under test: a conversation that so far holds a system prompt
/// and the user's request.
struct Fixture {
    fake: FakeProvider,
    settings: Settings,
    toolbox: Arc<FakeToolbox>,
    tools: Vec<ToolDef>,
    ledger: Ledger,
    events: Recorder,
    history: Vec<Message>,
    cancel: CancellationToken,
    limit: CallLimit,
}

impl Fixture {
    fn new() -> Fixture {
        Fixture::with(FakeProvider::new(), settings())
    }

    fn with(fake: FakeProvider, settings: Settings) -> Fixture {
        Fixture {
            ledger: Ledger::new(&settings, fake.kind(), clock()),
            fake,
            settings,
            toolbox: FakeToolbox::new(),
            tools: vec![tool("read_file"), tool("run_command"), tool("write_file")],
            events: Recorder::default(),
            history: vec![Message::system("be brief"), Message::user("go")],
            cancel: CancellationToken::new(),
            limit: CallLimit::Rounds(10),
        }
    }

    async fn run(&mut self) -> TurnOutcome {
        let client = client(&self.fake, &self.settings);
        let setup = TurnSetup {
            call: ModelCall {
                client: &client,
                model: self.settings.model(),
                effort: self.settings.effort(),
                tools: &self.tools,
                session_key: Some("conversation-1"),
            },
            toolbox: Some(self.toolbox.as_ref()),
            approval: self.settings.approval_mode(),
            limit: self.limit,
            auto_compact: self.settings.auto_compact(),
        };
        run_turn(
            &setup,
            &mut self.history,
            &mut self.ledger,
            &self.events,
            &self.cancel,
        )
        .await
    }

    /// The stored messages after the system prompt and the request, as
    /// `role: text` with the calls and the answered call id attached.
    fn stored(&self) -> Vec<String> {
        self.history[2..]
            .iter()
            .map(|message| {
                let calls: Vec<&str> = message
                    .tool_calls
                    .iter()
                    .map(|call| call.id.as_str())
                    .collect();
                let mut line = format!("{}: {}", message.role, message.text());
                if !calls.is_empty() {
                    line.push_str(&format!(" [calls {}]", calls.join(",")));
                }
                if let Some(id) = &message.tool_call_id {
                    line.push_str(&format!(" [answers {id}]"));
                }
                if message.is_error {
                    line.push_str(" [error]");
                }
                line
            })
            .collect()
    }
}

fn usage(input: u64, output: u64) -> Usage {
    Usage {
        input,
        output,
        ..Usage::default()
    }
}

#[tokio::test]
async fn a_turn_runs_the_tools_the_model_asks_for_until_it_answers() {
    let mut turn = Fixture::new();
    turn.fake.reply(
        Reply::new()
            .reasoning("the file first")
            .text("Let me look.")
            .tool_call("call_1", "read_file", r#"{"path":"a.txt"}"#),
    );
    turn.fake.reply(
        Reply::new()
            .tool_call("call_2", "run_command", r#"{"command":"ls"}"#)
            .tool_call("call_3", "read_file", r#"{"path":"b.txt"}"#),
    );
    turn.fake.reply(Reply::new().text("  Both are empty.\n"));

    let outcome = turn.run().await;

    assert_eq!(outcome.end, TurnEnd::Complete);
    assert_eq!(outcome.text, "Both are empty.");
    assert_eq!(outcome.rounds, 3);
    assert!(outcome.stored);
    assert_eq!(
        turn.toolbox.ran(),
        ["read_file", "run_command", "read_file"]
    );
    assert_eq!(
        turn.stored(),
        [
            "assistant: Let me look. [calls call_1]",
            "tool: ran read_file [answers call_1]",
            "assistant:  [calls call_2,call_3]",
            "tool: ran run_command [answers call_2]",
            "tool: ran read_file [answers call_3]",
            "assistant:   Both are empty.\n",
        ]
    );
    assert_eq!(turn.history[3].name.as_deref(), Some("read_file"));
    assert_eq!(
        turn.events.lines(),
        [
            "thinking the file first",
            "text Let me look.",
            "start call_1 read_file",
            "output call_1 working",
            "finish call_1 Ok",
            "start call_2 run_command",
            "output call_2 working",
            "finish call_2 Ok",
            "start call_3 read_file",
            "output call_3 working",
            "finish call_3 Ok",
            "text   Both are empty.\n",
        ]
    );
}

#[tokio::test]
async fn every_request_of_a_turn_has_the_same_model_tools_and_session() {
    let mut turn = Fixture::new();
    turn.fake
        .reply(Reply::new().tool_call("call_1", "read_file", "{}"));
    turn.fake.reply(Reply::new().text("done"));

    turn.run().await;

    let requests = turn.fake.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(request.model, "test-model");
        assert_eq!(request.tools, turn.tools);
        assert_eq!(request.session.as_deref(), Some("conversation-1"));
        assert_eq!(request.messages[0], Message::system("be brief"));
    }
    // The second request carries the first round: the call and its result.
    assert_eq!(requests[1].messages.len(), 4);
    assert_eq!(requests[1].messages[3].role, MessageRole::Tool);
}

#[tokio::test]
async fn a_tool_that_fails_or_is_refused_is_stored_as_an_error_result() {
    let mut turn = Fixture::new();
    turn.toolbox.answers(
        "run_command",
        ToolStatus::Denied,
        "Command rejected by user.",
    );
    turn.fake
        .reply(Reply::new().tool_call("call_1", "run_command", r#"{"command":"rm x"}"#));
    turn.fake.reply(Reply::new().text("I will not."));

    turn.run().await;

    assert_eq!(
        turn.stored()[1],
        "tool: Command rejected by user. [answers call_1] [error]"
    );
    assert!(
        turn.events
            .lines()
            .contains(&"finish call_1 Denied".to_owned())
    );
}

#[tokio::test]
async fn a_cancelled_turn_makes_no_model_call() {
    let mut turn = Fixture::new();
    turn.cancel.cancel();

    let outcome = turn.run().await;

    assert_eq!(outcome.end, TurnEnd::Cancelled);
    assert_eq!(outcome.rounds, 0);
    assert!(!outcome.stored);
    assert!(turn.fake.requests().is_empty());
    assert_eq!(turn.history.len(), 2);
}

#[tokio::test]
async fn cancelling_while_the_model_speaks_keeps_what_it_said() {
    let mut turn = Fixture::new();
    turn.events = Recorder::cancelling_on_text(&turn.cancel);
    turn.fake.reply(
        Reply::new()
            .text("The first half")
            .event(StreamEvent::ToolCall(ToolCallDelta {
                index: Some(0),
                id: Some("call_1".to_owned()),
                name: Some("write_file".to_owned()),
                arguments: r#"{"path":"a"#.to_owned(),
            }))
            .hangs(),
    );

    let outcome = turn.run().await;

    assert_eq!(outcome.end, TurnEnd::Cancelled);
    assert_eq!(outcome.text, "The first half");
    assert!(outcome.stored);
    // The provider was polled until it had acknowledged the cancellation.
    assert_eq!(turn.fake.cancellations(), 1);
    // The call that was still streaming is dropped; nothing ran.
    assert_eq!(turn.stored(), ["assistant: The first half"]);
    assert!(turn.toolbox.ran().is_empty());
}

#[tokio::test]
async fn cancelling_between_tool_calls_answers_the_rest_without_running_them() {
    let mut turn = Fixture::new();
    turn.toolbox.cancels_during("run_command", &turn.cancel);
    turn.fake.reply(
        Reply::new()
            .tool_call("call_1", "read_file", "{}")
            .tool_call("call_2", "run_command", r#"{"command":"make"}"#)
            .tool_call("call_3", "write_file", r#"{"path":"a","content":"b"}"#),
    );
    turn.fake.reply(Reply::new().text("never asked for"));

    let outcome = turn.run().await;

    assert_eq!(outcome.end, TurnEnd::Cancelled);
    assert_eq!(turn.toolbox.ran(), ["read_file", "run_command"]);
    assert_eq!(
        turn.stored(),
        [
            "assistant:  [calls call_1,call_2,call_3]",
            "tool: ran read_file [answers call_1]",
            "tool: Error: cancelled. [answers call_2] [error]",
            "tool: Error: not run, the turn was cancelled first. [answers call_3] [error]",
        ]
    );
    let lines = turn.events.lines();
    assert_eq!(
        lines[lines.len() - 2..],
        ["start call_3 write_file", "finish call_3 Cancelled"]
    );
    // No model call follows a cancellation.
    assert_eq!(turn.fake.requests().len(), 1);
    assert_eq!(turn.fake.unused_replies(), 1);
}

#[tokio::test]
async fn the_round_cap_ends_the_turn_after_the_tools_of_the_last_round() {
    let mut turn = Fixture::new();
    turn.limit = CallLimit::Rounds(2);
    for round in 1..=3 {
        turn.fake
            .reply(Reply::new().text(format!("step {round}")).tool_call(
                format!("call_{round}"),
                "read_file",
                "{}",
            ));
    }

    let outcome = turn.run().await;

    assert_eq!(outcome.end, TurnEnd::RoundCap { rounds: 2 });
    assert_eq!(outcome.rounds, 2);
    assert_eq!(outcome.text, "step 2");
    assert_eq!(turn.fake.requests().len(), 2);
    assert_eq!(turn.toolbox.ran().len(), 2);
    assert_eq!(turn.history.last().unwrap().role, MessageRole::Tool);
    assert_eq!(
        turn.events.lines().last().unwrap(),
        "notice stopped after 2 model calls, the limit for one turn; ask to continue"
    );
}

#[tokio::test]
async fn an_agents_step_limit_is_reported_as_that_and_not_as_a_turns_round_cap() {
    let mut turn = Fixture::new();
    turn.limit = CallLimit::Steps {
        calls: 1,
        resumable: true,
    };
    turn.fake
        .reply(Reply::new().tool_call("call_1", "read_file", "{}"));

    let outcome = turn.run().await;

    assert_eq!(outcome.end, TurnEnd::StepLimit { steps: 1 });
    assert_eq!(outcome.end.as_str(), "step_limit");
    // One call is "1 model call", and nothing tells an agent to "ask".
    assert_eq!(
        turn.events.lines().last().unwrap(),
        "notice stopped after 1 model call, the step limit of this run (--max-steps); resume \
         its session to go on"
    );
    // A run without a session name has nothing to resume.
    assert_eq!(
        Notice::StepLimit {
            steps: 50,
            resumable: false,
        }
        .to_string(),
        "stopped after 50 model calls, the step limit of this run (--max-steps)"
    );
    assert_eq!(
        Notice::RoundCap { rounds: 1 }.to_string(),
        "stopped after 1 model call, the limit for one turn; ask to continue"
    );
}

#[tokio::test]
async fn what_the_model_said_in_an_earlier_round_outlives_a_later_round_without_words() {
    let mut turn = Fixture::new();
    turn.fake.reply(
        Reply::new()
            .text("I found the bug in parser.rs and will fix it now.")
            .tool_call("call_1", "write_file", r#"{"path":"a","content":"b"}"#),
    );
    turn.fake.reply(Reply::failure(
        ApiError::new(ProviderKind::OpenAi, 400, "bad request").into(),
    ));

    let outcome = turn.run().await;

    assert!(matches!(outcome.end, TurnEnd::Failed(_)));
    assert_eq!(outcome.rounds, 2);
    // The last call said nothing; the turn as a whole did.
    assert_eq!(outcome.text, "");
    assert_eq!(
        outcome.last_said,
        "I found the bug in parser.rs and will fix it now."
    );
    assert!(outcome.stored);
}

#[tokio::test]
async fn a_turn_dropped_in_the_middle_of_a_tool_call_leaves_every_call_answered() {
    let mut turn = Fixture::new();
    let begun = turn.toolbox.hangs_during("run_command");
    turn.fake.reply(
        Reply::new()
            .tool_call("call_1", "read_file", "{}")
            .tool_call("call_2", "run_command", r#"{"command":"make"}"#)
            .tool_call("call_3", "write_file", r#"{"path":"a","content":"b"}"#),
    );

    // What a front end does that races the turn against a quit signal.
    tokio::select! {
        _ = turn.run() => panic!("the tool never returns"),
        () = begun.notified() => {}
    }

    assert_eq!(turn.toolbox.ran(), ["read_file", "run_command"]);
    assert_eq!(
        turn.stored(),
        [
            "assistant:  [calls call_1,call_2,call_3]",
            "tool: ran read_file [answers call_1]",
            "tool: Error: the turn was abandoned before this call had a result. [answers call_2] \
             [error]",
            "tool: Error: the turn was abandoned before this call had a result. [answers call_3] \
             [error]",
        ]
    );
}

#[tokio::test]
async fn the_round_cap_comes_from_the_settings_and_defaults_to_200() {
    assert_eq!(round_cap(&settings()), DEFAULT_ROUND_CAP);
    assert_eq!(round_cap(&settings_from("max_tool_rounds: 0\n")), 200);
    assert_eq!(round_cap(&settings_from("max_tool_rounds: 7\n")), 7);
}

#[tokio::test]
async fn an_answer_cut_at_the_output_limit_is_kept_and_said_to_be_cut() {
    let mut turn = Fixture::new();
    turn.fake.reply(
        Reply::new()
            .text("The answer starts")
            .stops_with(StopReason::MaxTokens),
    );

    let outcome = turn.run().await;

    assert_eq!(
        outcome.end,
        TurnEnd::Stopped {
            reason: StopReason::MaxTokens,
            detail: None
        }
    );
    assert_eq!(turn.stored(), ["assistant: The answer starts"]);
    assert_eq!(
        turn.events.lines(),
        [
            "text The answer starts",
            "notice output cut at the token limit"
        ]
    );
}

#[tokio::test]
async fn tool_calls_of_a_cut_response_do_not_run_and_the_model_is_told() {
    let mut turn = Fixture::new();
    turn.fake.reply(
        Reply::new()
            .tool_call("call_1", "read_file", r#"{"path":"a"}"#)
            .tool_call("call_2", "write_file", r#"{"path":"big","content":"aaaa"#)
            .stops_with(StopReason::MaxTokens),
    );
    turn.fake
        .reply(Reply::new().text("In smaller parts, then."));

    let outcome = turn.run().await;

    assert_eq!(outcome.end, TurnEnd::Complete);
    assert!(turn.toolbox.ran().is_empty());
    let stored = turn.stored();
    assert_eq!(stored[0], "assistant:  [calls call_1,call_2]");
    assert!(stored[1].starts_with("tool: Error: read_file was not run."));
    assert!(stored[1].ends_with("[answers call_1] [error]"));
    assert!(stored[2].contains("cut off by the output-token limit"));
    assert!(stored[2].contains("write only its first part with write_file"));
    assert!(!stored[1].contains("write only its first part"));
    assert_eq!(
        turn.events.lines()[..5],
        [
            "notice output cut at the token limit",
            "start call_1 read_file",
            "finish call_1 Error",
            "start call_2 write_file",
            "finish call_2 Error",
        ]
    );
}

#[tokio::test]
async fn a_turn_stopped_by_the_context_window_or_a_refusal_runs_nothing() {
    for reason in [
        StopReason::ContextWindow,
        StopReason::Refusal,
        StopReason::Filtered,
        StopReason::Other,
    ] {
        let mut turn = Fixture::new();
        turn.fake.reply(
            Reply::new()
                .text("so far")
                .tool_call("call_1", "run_command", r#"{"command":"ls"}"#)
                .event(StreamEvent::Stop {
                    reason,
                    detail: Some("policy".to_owned()),
                })
                .cut_off(),
        );

        let outcome = turn.run().await;

        assert_eq!(
            outcome.end,
            TurnEnd::Stopped {
                reason,
                detail: Some("policy".to_owned())
            }
        );
        assert!(turn.toolbox.ran().is_empty(), "{reason}");
        // The call is not kept, so no result is owed.
        assert_eq!(turn.stored(), ["assistant: so far"], "{reason}");
        assert_eq!(turn.fake.requests().len(), 1);
        let notice = format!("notice {}: policy", reason.notice().unwrap());
        assert!(turn.events.lines().contains(&notice), "{reason}");
    }
}

#[tokio::test]
async fn a_retry_is_announced_and_the_turn_goes_on() {
    let mut turn = Fixture::new();
    turn.fake.reply(Reply::failure(
        ApiError::new(ProviderKind::OpenAi, 503, "try later").into(),
    ));
    turn.fake.reply(Reply::new().text("Here I am."));

    let outcome = turn.run().await;

    assert_eq!(outcome.end, TurnEnd::Complete);
    assert_eq!(outcome.rounds, 1);
    assert_eq!(turn.events.lines(), ["retry 1", "text Here I am."]);
    let events = turn.events.events();
    let Event::Retry(notice) = &events[0] else {
        panic!("expected a retry notice, got {:?}", events[0]);
    };
    assert_eq!(notice.error.status(), Some(503));
    assert_eq!(notice.max_attempts, 3);
}

#[tokio::test]
async fn a_failure_in_mid_answer_keeps_the_text_and_reports_the_usage() {
    let mut turn = Fixture::new();
    turn.fake
        .reply(Reply::new().tool_call("call_1", "read_file", "{}"));
    turn.fake.reply(
        Reply::new()
            .usage(usage(120, 30))
            .text("Half of the")
            .fails_with(AiError::network("connection reset")),
    );

    let outcome = turn.run().await;

    assert_eq!(
        outcome.end,
        TurnEnd::Failed(AiError::network("connection reset"))
    );
    assert_eq!(outcome.text, "Half of the");
    // The finished tool round stays, and so does what arrived after it.
    assert_eq!(
        turn.stored(),
        [
            "assistant:  [calls call_1]",
            "tool: ran read_file [answers call_1]",
            "assistant: Half of the",
        ]
    );
    assert!(turn.events.lines().contains(&"usage 150".to_owned()));
}

#[tokio::test]
async fn an_answer_that_breaks_off_without_a_stop_is_a_failure_not_an_answer() {
    let mut turn = Fixture::new();
    turn.fake.reply(Reply::new().text("It was").cut_off());

    let outcome = turn.run().await;

    assert!(
        matches!(outcome.end, TurnEnd::Failed(AiError::Network { .. })),
        "{:?}",
        outcome.end
    );
    assert_eq!(turn.stored(), ["assistant: It was"]);
}

#[tokio::test]
async fn a_failure_before_any_answer_stores_nothing() {
    let mut turn = Fixture::new();
    turn.fake.reply(Reply::failure(
        ApiError::new(ProviderKind::OpenAi, 401, "bad key").into(),
    ));

    let outcome = turn.run().await;

    assert!(matches!(outcome.end, TurnEnd::Failed(AiError::Api(_))));
    assert!(!outcome.stored);
    assert_eq!(turn.history.len(), 2);
}

#[tokio::test]
async fn an_answer_that_says_nothing_is_an_error_and_is_not_stored() {
    for reply in [
        Reply::new(),
        Reply::new().text(" \n"),
        Reply::new().reasoning("thought about it"),
    ] {
        let mut turn = Fixture::new();
        turn.fake.reply(reply);

        let outcome = turn.run().await;

        assert_eq!(outcome.end, TurnEnd::Failed(AiError::EmptyResponse));
        assert!(!outcome.stored);
        assert_eq!(turn.history.len(), 2);
    }
}

#[tokio::test]
async fn a_call_with_unusable_arguments_gets_an_error_result_and_does_not_run() {
    let mut turn = Fixture::new();
    turn.fake.reply(
        Reply::new()
            .tool_call("call_1", "write_file", r#"{"path":"a","content":"#)
            .tool_call("call_2", "read_file", ""),
    );
    turn.fake.reply(Reply::new().text("Again, then."));

    turn.run().await;

    // A call without arguments is an empty object and runs.
    assert_eq!(turn.toolbox.ran(), ["read_file"]);
    let stored = turn.stored();
    assert!(
        stored[1]
            .starts_with("tool: Error: the arguments of this write_file call are not valid JSON"),
        "{}",
        stored[1]
    );
    assert!(stored[1].ends_with("[answers call_1] [error]"));
    assert_eq!(stored[2], "tool: ran read_file [answers call_2]");
}

#[tokio::test]
async fn a_call_in_a_conversation_without_tools_gets_an_error_result() {
    let mut turn = Fixture::new();
    turn.fake
        .reply(Reply::new().tool_call("call_1", "read_file", "{}"));
    turn.fake.reply(Reply::new().text("I cannot look."));
    let client = client(&turn.fake, &turn.settings);
    let setup = TurnSetup {
        call: ModelCall {
            client: &client,
            model: "test-model",
            effort: Effort::None,
            tools: &[],
            session_key: None,
        },
        toolbox: None,
        approval: ApprovalMode::Default,
        limit: CallLimit::Rounds(5),
        auto_compact: false,
    };

    let outcome = run_turn(
        &setup,
        &mut turn.history,
        &mut turn.ledger,
        &turn.events,
        &turn.cancel,
    )
    .await;

    assert_eq!(outcome.end, TurnEnd::Complete);
    assert_eq!(
        turn.stored()[1],
        "tool: Error: no tool named read_file is available in this conversation. \
         [answers call_1] [error]"
    );
}

#[tokio::test]
async fn what_the_provider_wants_replayed_is_stored_and_sent_back() {
    let fake = FakeProvider::new().with_kind(ProviderKind::Anthropic);
    let mut turn = Fixture::with(fake, settings());
    let state = json!({"blocks": [{"type": "thinking", "signature": "sig"}]});
    turn.fake.reply(
        Reply::new()
            .event(StreamEvent::ProviderState(json!({"blocks": []})))
            .text("Looking.")
            .event(StreamEvent::ProviderState(state.clone()))
            .tool_call("call_1", "read_file", "{}"),
    );
    turn.fake.reply(Reply::new().text("Done."));

    turn.run().await;

    // The last state the provider sent is the one kept, under its name.
    let stored = &turn.history[2];
    assert_eq!(stored.state_for(ProviderKind::Anthropic), Some(&state));
    assert_eq!(stored.state_for(ProviderKind::OpenAi), None);
    let replayed = &turn.fake.requests()[1].messages[2];
    assert_eq!(replayed.state_for(ProviderKind::Anthropic), Some(&state));
}

#[tokio::test]
async fn a_service_that_runs_its_own_tools_is_shown_with_the_same_events() {
    let fake = FakeProvider::new()
        .with_kind(ProviderKind::OpenClaw)
        .with_own_tools();
    let mut turn = Fixture::with(fake, settings());
    turn.tools = Vec::new();
    turn.fake.reply(
        Reply::new()
            .event(StreamEvent::ServerToolStart {
                id: Some("srv_1".to_owned()),
                name: "exec".to_owned(),
                arguments: r#"{"cmd":"ls"}"#.to_owned(),
            })
            .event(StreamEvent::ServerToolStart {
                id: None,
                name: "read".to_owned(),
                arguments: String::new(),
            })
            .event(StreamEvent::ServerToolResult {
                id: None,
                name: "read".to_owned(),
                result: "contents".to_owned(),
            })
            .event(StreamEvent::ServerToolResult {
                id: Some("srv_1".to_owned()),
                name: "exec".to_owned(),
                result: "a.txt".to_owned(),
            })
            .event(StreamEvent::ServerToolStart {
                id: None,
                name: "search".to_owned(),
                arguments: String::new(),
            })
            .text("Two files."),
    );

    let outcome = turn.run().await;

    assert_eq!(outcome.end, TurnEnd::Complete);
    assert_eq!(outcome.rounds, 1);
    assert_eq!(
        turn.events.lines(),
        [
            "start srv_1 exec",
            "start remote_2 read",
            "finish remote_2 Ok",
            "finish srv_1 Ok",
            "start remote_3 search",
            "text Two files.",
            // A call whose result never came is not left running.
            "finish remote_3 Error",
        ]
    );
    // None of it is a local call: nothing ran here, nothing but the answer
    // is stored.
    assert!(turn.toolbox.ran().is_empty());
    assert_eq!(turn.stored(), ["assistant: Two files."]);
}

#[tokio::test]
async fn usage_is_priced_added_up_and_measured_against_the_window() {
    let mut turn = Fixture::with(FakeProvider::new(), settings_from("model: gpt-6.2-sol\n"));
    turn.fake
        .reply(Reply::new().usage(usage(1_000_000, 100_000)).tool_call(
            "call_1",
            "read_file",
            "{}",
        ));
    turn.fake
        .reply(Reply::new().usage(usage(50_000, 10_000)).text("Done."));

    turn.run().await;

    let reports: Vec<UsageReport> = turn
        .events
        .events()
        .into_iter()
        .filter_map(|event| match event {
            Event::Usage(report) => Some(report),
            _ => None,
        })
        .collect();
    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0].model, "gpt-6.2-sol");
    // 1M input tokens at $2 and 100k output tokens at $10 per million; the
    // long-prompt card doubles the input rate and adds half to the output.
    let first = reports[0].cost.unwrap();
    assert!((first - 5.5).abs() < 1e-9, "{first}");
    let second = reports[1].cost.unwrap();
    assert!((second - 0.2).abs() < 1e-9, "{second}");
    assert_eq!(reports[1].session.calls, 2);
    assert_eq!(reports[1].session.usage.input, 1_050_000);
    assert_eq!(reports[1].session.usage.output, 110_000);
    assert!((reports[1].session.cost - 5.7).abs() < 1e-9);
    assert_eq!(reports[1].session.unpriced_calls, 0);
    // The window of this model is known to exceed the 272,000 tokens its
    // short-context prices end at.
    assert_eq!(
        reports[1].context,
        ContextFill {
            used: 60_000,
            window: 272_000
        }
    );
    assert_eq!(turn.ledger.totals(), reports[1].session);
}

#[tokio::test]
async fn a_model_without_a_price_is_counted_as_unpriced() {
    let mut turn = Fixture::new();
    turn.fake
        .reply(Reply::new().usage(usage(10, 5)).text("Hello."));

    turn.run().await;

    let totals = turn.ledger.totals();
    assert_eq!(totals.calls, 1);
    assert_eq!(totals.unpriced_calls, 1);
    assert_eq!(totals.cost, 0.0);
}

#[tokio::test]
async fn a_nearly_full_window_is_compacted_between_rounds_when_asked_for() {
    let settings = settings_from("model: test-model\nauto_compact: true\n");
    let mut turn = Fixture::with(FakeProvider::new(), settings);
    turn.fake
        .reply(
            Reply::new()
                .usage(usage(79_000, 1_000))
                .tool_call("call_1", "read_file", "{}"),
        );
    turn.fake.reply(
        Reply::new()
            .usage(usage(80_500, 100))
            .tool_call("call_2", "read_file", "{}"),
    );
    turn.fake
        .reply(Reply::new().usage(usage(81_000, 300)).text("The summary."));
    turn.fake
        .reply(Reply::new().usage(usage(900, 20)).text("Finished."));

    let outcome = turn.run().await;

    assert_eq!(outcome.end, TurnEnd::Complete);
    // 80,600 of 100,000 tokens is past the mark of 80%; 80,000 was not.
    let requests = turn.fake.requests();
    assert_eq!(requests.len(), 4);
    let asked = requests[2].messages.last().unwrap();
    assert_eq!(asked.role, MessageRole::User);
    assert!(
        asked
            .text()
            .starts_with("Write a summary of this conversation")
    );
    // The side request is the conversation's own: same prompt, same tools.
    assert_eq!(requests[2].messages[0], Message::system("be brief"));
    assert_eq!(requests[2].tools, turn.tools);
    assert_eq!(requests[2].messages.len(), 7);

    let roles: Vec<MessageRole> = turn.history.iter().map(|message| message.role).collect();
    assert_eq!(
        roles,
        [
            MessageRole::System,
            MessageRole::User,
            MessageRole::Assistant,
            MessageRole::User,
            MessageRole::Assistant,
        ]
    );
    assert_eq!(turn.history[2].text(), "The summary.");
    assert_eq!(
        turn.history[3].text(),
        "Continue the task from where your summary leaves off."
    );
    assert_eq!(turn.history[4].text(), "Finished.");
    // The summary request is announced before it is made: it shows nothing
    // while it runs, and it takes as long as any answer.
    let lines = turn.events.lines();
    let announced = lines
        .iter()
        .position(|line| {
            line == "notice the context window is nearly full: summarising the conversation"
        })
        .unwrap();
    assert_eq!(
        lines[announced + 1..announced + 3],
        [
            "usage 81300",
            "notice conversation compacted: 5 messages summarised",
        ]
    );
    assert_eq!(outcome.compacted, [5]);
    // The summary is not shown as the answer.
    assert_eq!(turn.events.text(), "Finished.");
}

#[tokio::test]
async fn a_compaction_that_fails_is_reported_and_the_turn_goes_on_as_it_was() {
    let settings = settings_from("model: test-model\nauto_compact: true\n");
    let mut turn = Fixture::with(FakeProvider::new(), settings);
    turn.fake.reply(
        Reply::new()
            .usage(usage(90_000, 0))
            .tool_call("call_1", "read_file", "{}"),
    );
    turn.fake.reply(
        Reply::new()
            .text("A summ")
            .stops_with(StopReason::MaxTokens),
    );
    turn.fake.reply(
        Reply::new()
            .usage(usage(95_000, 0))
            .tool_call("call_2", "read_file", "{}"),
    );
    turn.fake.reply(Reply::new().text("Finished."));

    let outcome = turn.run().await;

    assert_eq!(outcome.end, TurnEnd::Complete);
    // One attempt only: the second round is past the mark as well.
    assert_eq!(turn.fake.requests().len(), 4);
    assert_eq!(turn.history.len(), 7);
    assert!(outcome.compacted.is_empty());
    assert!(
        turn.events.lines().contains(
            &"notice could not compact the conversation: the model wrote no usable summary \
          (output cut at the token limit)"
                .to_owned()
        )
    );
}
