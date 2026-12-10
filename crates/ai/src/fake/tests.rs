use std::sync::Arc;

use futures_util::FutureExt;
use serde_json::json;

use super::*;
use crate::error::ApiError;
use crate::turn::{Turn, TurnBuilder};
use crate::types::{Message, MessageRole, ToolDef};

/// Drains one model call the way every caller does. On a failure the turn
/// holds what arrived before it.
async fn ask(provider: &dyn Provider, request: &ChatRequest) -> (Turn, Option<AiError>) {
    let mut builder = TurnBuilder::new();
    let mut events = match provider.stream(request, CancellationToken::new()).await {
        Ok(events) => events,
        Err(error) => return (builder.finish(), Some(error)),
    };
    while let Some(event) = events.next().await {
        match event {
            Ok(event) => builder.push(&event),
            Err(error) => return (builder.finish(), Some(error)),
        }
    }
    (builder.finish(), None)
}

fn request(messages: &[Message]) -> ChatRequest {
    ChatRequest::new("test-model", messages.to_vec())
}

#[tokio::test]
async fn a_scripted_tool_conversation_plays_out_over_several_rounds() {
    let fake = FakeProvider::new().with_kind(ProviderKind::Anthropic);
    fake.reply(
        Reply::new()
            .reasoning("I should look at the directory first.")
            .text("Let me look.")
            .tool_call("toolu_1", "list_directory", r#"{"path":"."}"#)
            .event(StreamEvent::ProviderState(json!({"thinking": ["sig-1"]})))
            .usage(Usage {
                input: 120,
                output: 30,
                ..Usage::default()
            }),
    );
    fake.reply(
        Reply::new()
            .tool_call("toolu_2", "read_file", r#"{"path":"a.txt"}"#)
            .tool_call("toolu_3", "read_file", r#"{"path":"b.txt"}"#),
    );
    fake.reply(Reply::new().text("Both files are empty."));

    // The handle the test keeps and the provider the loop drives share one
    // script.
    let provider: Arc<dyn Provider> = Arc::new(fake.clone());
    let mut history = vec![
        Message::system("You are a test."),
        Message::user("What is in here?"),
    ];
    let mut rounds = 0;
    let answer = loop {
        rounds += 1;
        let mut call = request(&history);
        call.tools = vec![ToolDef::new(
            "list_directory",
            "List a directory",
            json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        )];
        let (turn, error) = ask(provider.as_ref(), &call).await;
        assert_eq!(error, None);
        let stop = turn.stop;
        let calls = turn.tool_calls.clone();
        let text = turn.text.clone();
        history.push(turn.into_message(provider.kind()));
        if stop != Some(StopReason::ToolUse) {
            break text;
        }
        for call in &calls {
            history.push(Message::tool_result(call, format!("ran {}", call.name)));
        }
    };

    assert_eq!(answer, "Both files are empty.");
    assert_eq!(rounds, 3);
    assert_eq!(fake.unused_replies(), 0);

    let roles: Vec<MessageRole> = history.iter().map(|message| message.role).collect();
    assert_eq!(
        roles,
        [
            MessageRole::System,
            MessageRole::User,
            MessageRole::Assistant,
            MessageRole::Tool,
            MessageRole::Assistant,
            MessageRole::Tool,
            MessageRole::Tool,
            MessageRole::Assistant,
        ]
    );
    // The first assistant turn kept what its provider wants replayed, and
    // only that provider can read it.
    assert_eq!(
        history[2].state_for(ProviderKind::Anthropic),
        Some(&json!({"thinking": ["sig-1"]}))
    );
    assert_eq!(history[2].state_for(ProviderKind::OpenAi), None);
    assert_eq!(history[6].tool_call_id.as_deref(), Some("toolu_3"));
    assert_eq!(history[6].name.as_deref(), Some("read_file"));

    // Each request was recorded as sent: the history grew by one round each
    // time and the tools travelled with it.
    let seen = fake.requests();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0].messages, history[..2]);
    assert_eq!(seen[1].messages, history[..4]);
    assert_eq!(seen[2].messages, history[..7]);
    assert!(seen.iter().all(|request| request.model == "test-model"));
    assert_eq!(seen[1].tools[0].name, "list_directory");
}

#[tokio::test]
async fn a_reply_delivers_its_events_in_order_then_stops() {
    let fake = FakeProvider::new();
    fake.reply(
        Reply::new()
            .reasoning("hm")
            .text("Hel")
            .text("lo")
            .usage(Usage {
                input: 3,
                output: 2,
                ..Usage::default()
            }),
    );
    let events: Vec<_> = fake
        .stream(&request(&[Message::user("hi")]), CancellationToken::new())
        .await
        .unwrap()
        .collect()
        .await;
    assert_eq!(
        events,
        [
            Ok(StreamEvent::Reasoning("hm".into())),
            Ok(StreamEvent::Text("Hel".into())),
            Ok(StreamEvent::Text("lo".into())),
            Ok(StreamEvent::Usage(Usage {
                input: 3,
                output: 2,
                ..Usage::default()
            })),
            Ok(StreamEvent::stop(StopReason::End)),
        ]
    );
}

#[tokio::test]
async fn the_stop_reason_follows_the_events_unless_scripted() {
    let fake = FakeProvider::new();
    fake.reply(Reply::new().tool_call("c1", "glob", "{}"));
    fake.reply(Reply::new().text("cut").stops_with(StopReason::MaxTokens));
    fake.reply(Reply::new().text("lost").cut_off());

    let ask_once = || async { ask(&fake, &request(&[Message::user("go")])).await.0 };
    assert_eq!(ask_once().await.stop, Some(StopReason::ToolUse));
    assert_eq!(ask_once().await.stop, Some(StopReason::MaxTokens));
    let lost = ask_once().await;
    assert_eq!(lost.stop, None);
    assert_eq!(lost.text, "lost");
}

#[tokio::test]
async fn a_failure_before_the_response_can_be_followed_by_a_success() {
    let fake = FakeProvider::new();
    let overloaded: AiError = ApiError::new(ProviderKind::OpenAi, 529, "Overloaded").into();
    fake.reply(Reply::failure(overloaded.clone()));
    fake.reply(Reply::new().text("second time lucky"));

    let call = request(&[Message::user("hi")]);
    let (turn, error) = ask(&fake, &call).await;
    assert_eq!(error, Some(overloaded));
    assert!(turn.is_empty());

    let (turn, error) = ask(&fake, &call).await;
    assert_eq!(error, None);
    assert_eq!(turn.text, "second time lucky");
    // Both attempts were recorded.
    assert_eq!(fake.requests(), [call.clone(), call]);
}

#[tokio::test]
async fn a_failure_inside_the_stream_leaves_what_arrived_before_it() {
    let fake = FakeProvider::new();
    fake.reply(
        Reply::new()
            .text("The answer is")
            .usage(Usage {
                input: 10,
                output: 4,
                ..Usage::default()
            })
            .fails_with(AiError::network("connection reset")),
    );

    let (turn, error) = ask(&fake, &request(&[Message::user("hi")])).await;
    assert_eq!(error, Some(AiError::network("connection reset")));
    assert_eq!(turn.text, "The answer is");
    assert_eq!(turn.stop, None);
    assert_eq!(turn.usage.map(|usage| usage.output), Some(4));
}

#[tokio::test]
async fn a_call_nobody_scripted_fails_instead_of_inventing_an_answer() {
    let fake = FakeProvider::new();
    fake.reply(Reply::new().text("only one"));
    let call = request(&[Message::user("hi")]);

    assert_eq!(ask(&fake, &call).await.0.text, "only one");
    let (turn, error) = ask(&fake, &call).await;
    assert!(turn.is_empty());
    assert_eq!(
        error.map(|error| error.to_string()).as_deref(),
        Some("cannot read the fake provider's script: no reply queued for model call 2")
    );
    // The unanswered request is still on record.
    assert_eq!(fake.requests().len(), 2);
}

#[tokio::test]
async fn a_hanging_reply_stays_open_after_its_events() {
    let fake = FakeProvider::new();
    fake.reply(Reply::new().text("thinking about it").hangs());

    let cancel = CancellationToken::new();
    let mut events = fake
        .stream(&request(&[Message::user("hi")]), cancel.clone())
        .await
        .unwrap();
    assert_eq!(
        events.next().await,
        Some(Ok(StreamEvent::Text("thinking about it".into())))
    );
    // Neither a next event nor the end, for as long as nobody cancels.
    assert_eq!(events.next().now_or_never(), None);
    assert_eq!(events.next().now_or_never(), None);
    assert_eq!(fake.cancellations(), 0);

    cancel.cancel();
    assert_eq!(events.next().await, Some(Err(AiError::Cancelled)));
    assert_eq!(events.next().await, None, "the stream ends with the error");
    assert_eq!(fake.cancellations(), 1);
}

#[tokio::test]
async fn a_call_started_with_a_cancelled_token_fails_and_keeps_its_reply_queued() {
    let fake = FakeProvider::new();
    fake.reply(Reply::new().text("never delivered"));
    let cancel = CancellationToken::new();
    cancel.cancel();
    let result = fake.stream(&request(&[Message::user("hi")]), cancel).await;
    assert!(matches!(result, Err(AiError::Cancelled)));
    assert_eq!(fake.cancellations(), 1);
    assert_eq!(fake.unused_replies(), 1);
    assert_eq!(fake.requests().len(), 1);
}

#[tokio::test]
async fn both_shapes_of_an_early_failure_deliver_no_event() {
    let overloaded = || {
        AiError::from(ApiError::in_stream(ProviderKind::Anthropic, "Overloaded").with_status(529))
    };
    let fake = FakeProvider::new().with_kind(ProviderKind::Anthropic);
    fake.reply(Reply::failure(overloaded()));
    fake.reply(Reply::new().fails_with(overloaded()));
    fake.reply(Reply::new().text("partial").fails_with(overloaded()));

    // The call itself fails.
    let call = fake
        .stream(&request(&[Message::user("hi")]), CancellationToken::new())
        .await;
    assert!(call.err().is_some_and(|error| error.is_retryable()));

    // The stream fails with its first item: still nothing was delivered.
    let mut events = fake
        .stream(&request(&[Message::user("hi")]), CancellationToken::new())
        .await
        .unwrap();
    let first = events.next().await.unwrap();
    assert!(first.is_err_and(|error| error.is_retryable()));

    // An event came first: the same error is now past the retry window,
    // which is the caller's to observe.
    let mut events = fake
        .stream(&request(&[Message::user("hi")]), CancellationToken::new())
        .await
        .unwrap();
    assert!(events.next().await.unwrap().is_ok());
    assert!(events.next().await.unwrap().is_err());
}

#[tokio::test]
async fn models_and_identity_are_what_the_test_says() {
    let fake = FakeProvider::new();
    assert_eq!(fake.kind(), ProviderKind::OpenAi);
    assert!(!fake.runs_own_tools());
    assert_eq!(fake.list_models().await, Ok(Vec::new()));

    let remote = FakeProvider::new()
        .with_kind(ProviderKind::OpenClaw)
        .with_own_tools()
        .with_models(["default"]);
    assert_eq!(remote.kind(), ProviderKind::OpenClaw);
    assert!(remote.runs_own_tools());
    assert_eq!(remote.list_models().await, Ok(vec!["default".to_owned()]));

    let rejected: AiError = ApiError::new(ProviderKind::Gemini, 401, "API key not valid").into();
    let locked_out = FakeProvider::new().with_models_error(rejected.clone());
    assert_eq!(locked_out.list_models().await, Err(rejected));
}

#[tokio::test]
async fn a_remote_agent_reports_its_own_tools_as_events() {
    let fake = FakeProvider::new()
        .with_kind(ProviderKind::OpenClaw)
        .with_own_tools();
    let start = StreamEvent::ServerToolStart {
        id: Some("t1".into()),
        name: "exec".into(),
        arguments: r#"{"command":"ls"}"#.into(),
    };
    let result = StreamEvent::ServerToolResult {
        id: Some("t1".into()),
        name: "exec".into(),
        result: "file1\nfile2".into(),
    };
    fake.reply(
        Reply::new()
            .event(StreamEvent::ProviderState(
                json!({"session_key": "gpterminal-1"}),
            ))
            .event(start.clone())
            .event(result.clone())
            .text("Two files."),
    );

    let events: Vec<_> = fake
        .stream(
            &request(&[Message::user("list the files")]),
            CancellationToken::new(),
        )
        .await
        .unwrap()
        .collect()
        .await;
    assert_eq!(events[1], Ok(start));
    assert_eq!(events[2], Ok(result));
    // The remote tools imply no local tool round.
    assert_eq!(events[4], Ok(StreamEvent::stop(StopReason::End)));
}
