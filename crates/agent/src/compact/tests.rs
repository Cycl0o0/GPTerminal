use gpterminal_ai::fake::{FakeProvider, Reply};
use gpterminal_ai::{Effort, ProviderKind, ToolCall, Usage};

use super::*;
use crate::events::Event;
use crate::events::testing::{Recorder, client, clock, settings, tool};

fn conversation() -> Vec<Message> {
    let call = ToolCall::new("call_1", "read_file", r#"{"path":"a.txt"}"#);
    vec![
        Message::system("be brief"),
        Message::user("what is in a.txt?"),
        Message::assistant_tool_calls("", vec![call.clone()]),
        Message::tool_result(&call, "File: a.txt\n\nhello"),
        Message::assistant("It says hello."),
    ]
}

async fn run(
    fake: &FakeProvider,
    history: &mut Vec<Message>,
    then: Then,
) -> (Result<Compaction, CompactError>, Recorder) {
    let settings = settings();
    let client = client(fake, &settings);
    let tools = [tool("read_file")];
    let call = ModelCall {
        client: &client,
        model: "test-model",
        effort: Effort::None,
        tools: &tools,
        session_key: None,
    };
    let mut ledger = Ledger::new(&settings, ProviderKind::OpenAi, clock());
    let events = Recorder::default();
    let result = compact(
        &call,
        history,
        then,
        &mut ledger,
        &events,
        &CancellationToken::new(),
    )
    .await;
    (result, events)
}

#[test]
fn windows_come_from_the_table_and_default_to_100k() {
    assert_eq!(context_window("claude-sonnet-5-5"), 1_000_000);
    assert_eq!(context_window("claude-haiku-4-5"), 200_000);
    assert_eq!(context_window("gemini-4-hydrogen"), 1_048_576);
    assert_eq!(context_window("models/gemini-4-carbon"), 1_048_576);
    // Not in the sheet: an older Claude, a small OpenAI model, a local one.
    assert_eq!(context_window("claude-opus-4"), DEFAULT_CONTEXT_WINDOW);
    assert_eq!(context_window("gpt-5.4-mini"), 100_000);
    assert_eq!(context_window("llama3"), 100_000);
}

#[test]
fn an_openai_model_priced_for_long_requests_has_at_least_that_window() {
    // Every provider's default model is one whose window is known.
    for model in ["gpt-6.2-sol", "gpt-6.2-astra", "gpt-5.4"] {
        assert_eq!(context_window(model), 272_000, "{model}");
    }
    // With the default model, compaction is due past 217,600 tokens and
    // not, as for an unknown model, past 80,000.
    let fill = |used| ContextFill {
        used,
        window: context_window("gpt-6.2-sol"),
    };
    assert!(!is_due(fill(100_000)));
    assert!(!is_due(fill(217_600)));
    assert!(is_due(fill(217_601)));
}

#[test]
fn a_dated_snapshot_has_the_window_of_its_model() {
    assert_eq!(context_window("claude-sonnet-5-5-20261001"), 1_000_000);
    assert_eq!(context_window("claude-haiku-4-5-20251001"), 200_000);
    assert_eq!(context_window("claude-haiku-4-5-latest"), 200_000);
    assert_eq!(context_window("gpt-6.2-sol-2026-10-01"), 272_000);
    assert_eq!(context_window(" claude-opus-5-5 "), 1_000_000);
    // Only a date is taken off: a model that merely begins like a listed
    // one is not that model.
    assert_eq!(context_window("claude-haiku-4-5-pro"), 100_000);
    assert_eq!(context_window("claude-opus-4-20250514"), 100_000);
    assert_eq!(context_window("gpt-6.2-sol-mini"), 100_000);
    assert_eq!(context_window("claude-haiku-4-5-2025"), 100_000);
}

#[test]
fn compaction_is_due_above_four_fifths_of_the_window() {
    let fill = |used| ContextFill {
        used,
        window: 100_000,
    };
    assert!(!is_due(fill(0)));
    assert!(!is_due(fill(80_000)));
    assert!(is_due(fill(80_001)));
    assert!(is_due(ContextFill {
        used: u64::MAX,
        window: u64::MAX / 2
    }));
}

#[tokio::test]
async fn the_models_summary_replaces_everything_but_the_system_prompt() {
    let fake = FakeProvider::new();
    fake.reply(
        Reply::new()
            .usage(Usage {
                input: 400,
                output: 30,
                ..Usage::default()
            })
            .text("  The user asked about a.txt; it says hello.\n"),
    );
    let mut history = conversation();

    let (result, events) = run(&fake, &mut history, Then::AwaitUser).await;

    assert_eq!(
        result,
        Ok(Compaction {
            replaced: 4,
            summary: "The user asked about a.txt; it says hello.".to_owned()
        })
    );
    assert_eq!(history.len(), 3);
    assert_eq!(history[0], Message::system("be brief"));
    assert_eq!(history[1], Message::user(INSTRUCTION));
    assert_eq!(
        history[2],
        Message::assistant("The user asked about a.txt; it says hello.")
    );

    // What was asked: the whole conversation, its tools, and the instruction.
    let request = &fake.requests()[0];
    assert_eq!(request.messages[..5], conversation()[..]);
    assert_eq!(request.messages[5], Message::user(INSTRUCTION));
    assert_eq!(request.tools, [tool("read_file")]);
    // The call is accounted for, and its text is not shown as an answer.
    assert_eq!(events.lines(), ["usage 430"]);
}

#[tokio::test]
async fn a_turn_in_progress_is_told_to_go_on_from_the_summary() {
    let fake = FakeProvider::new();
    fake.reply(Reply::new().text("Reading files for the user; b.txt is next."));
    let mut history = conversation();
    history.pop();

    let (result, _) = run(&fake, &mut history, Then::ContinueTurn).await;

    assert_eq!(result.unwrap().replaced, 3);
    assert_eq!(history.len(), 4);
    assert_eq!(history[3], Message::user(CONTINUE));
}

#[tokio::test]
async fn what_the_model_says_before_calling_a_tool_is_not_taken_for_the_summary() {
    let fake = FakeProvider::new();
    // The request offers the conversation's tools, so this can happen.
    fake.reply(
        Reply::new()
            .text("Let me check the file once more before I summarise.")
            .tool_call("call_9", "read_file", "{}"),
    );
    let mut history = conversation();

    let (result, _) = run(&fake, &mut history, Then::AwaitUser).await;

    let error = result.unwrap_err();
    assert_eq!(
        error,
        CompactError::NoSummary {
            reason: Some(StopReason::ToolUse)
        }
    );
    assert_eq!(
        error.to_string(),
        "the model wrote no usable summary (it called a tool instead)"
    );
    assert_eq!(history, conversation());
}

#[tokio::test]
async fn a_failed_compaction_leaves_the_history_untouched() {
    let cases: [(Reply, CompactError); 5] = [
        (
            // After the first piece of the answer nothing is retried.
            Reply::new()
                .text("The us")
                .fails_with(AiError::network("reset")),
            CompactError::Model(AiError::network("reset")),
        ),
        (
            Reply::new()
                .text("Half a summ")
                .stops_with(StopReason::MaxTokens),
            CompactError::NoSummary {
                reason: Some(StopReason::MaxTokens),
            },
        ),
        (
            Reply::new().tool_call("call_9", "read_file", "{}"),
            CompactError::NoSummary {
                reason: Some(StopReason::ToolUse),
            },
        ),
        (
            Reply::new().text("  \n"),
            CompactError::NoSummary { reason: None },
        ),
        (
            Reply::new().text("No.").stops_with(StopReason::Refusal),
            CompactError::NoSummary {
                reason: Some(StopReason::Refusal),
            },
        ),
    ];
    for (reply, expected) in cases {
        let fake = FakeProvider::new();
        fake.reply(reply);
        let mut history = conversation();

        let (result, _) = run(&fake, &mut history, Then::AwaitUser).await;

        assert_eq!(result, Err(expected));
        assert_eq!(history, conversation());
    }
}

#[tokio::test]
async fn a_conversation_that_has_hardly_begun_is_not_compacted() {
    let fake = FakeProvider::new();
    let mut history = vec![Message::system("be brief"), Message::user("hello")];

    let (result, _) = run(&fake, &mut history, Then::AwaitUser).await;

    assert_eq!(result, Err(CompactError::NothingToCompact));
    assert!(fake.requests().is_empty());
}

#[tokio::test]
async fn a_conversation_kept_by_a_remote_agent_is_not_compacted() {
    let fake = FakeProvider::new().with_own_tools();
    let mut history = conversation();

    let (result, _) = run(&fake, &mut history, Then::AwaitUser).await;

    assert_eq!(result, Err(CompactError::RemoteConversation));
    assert!(fake.requests().is_empty());
    assert_eq!(history, conversation());
}

#[tokio::test]
async fn a_cancelled_compaction_says_so() {
    let fake = FakeProvider::new();
    fake.reply(Reply::new().text("Summ").hangs());
    let settings = settings();
    let client = client(&fake, &settings);
    let call = ModelCall {
        client: &client,
        model: "test-model",
        effort: Effort::None,
        tools: &[],
        session_key: None,
    };
    let mut ledger = Ledger::new(&settings, ProviderKind::OpenAi, clock());
    let mut history = conversation();
    let cancel = CancellationToken::new();
    cancel.cancel();

    let result = compact(
        &call,
        &mut history,
        Then::AwaitUser,
        &mut ledger,
        &|_: Event| {},
        &cancel,
    )
    .await;

    let error = result.unwrap_err();
    assert!(error.is_cancelled());
    assert_eq!(error.exit_code(), exit::INTERRUPTED);
    assert_eq!(history, conversation());
}

/// Runs the automatic compaction on `history` after a call that used
/// `used` tokens of the window of 100,000.
async fn run_when_due(
    fake: &FakeProvider,
    history: &mut Vec<Message>,
    used: u64,
) -> (Automatic, Recorder) {
    let settings = settings();
    let tools = [tool("read_file")];
    let mut ledger = Ledger::new(&settings, ProviderKind::OpenAi, clock());
    let no_cancel = CancellationToken::new();

    // The earlier call goes to a service of its own, so that `fake` sees
    // the summary request and nothing else.
    let earlier = FakeProvider::new();
    earlier.reply(
        Reply::new()
            .usage(Usage {
                input: used,
                ..Usage::default()
            })
            .text("ok"),
    );
    let earlier_client = client(&earlier, &settings);
    let earlier_call = ModelCall {
        client: &earlier_client,
        model: "test-model",
        effort: Effort::None,
        tools: &tools,
        session_key: None,
    };
    let unseen = |_: Event| {};
    call_model(
        &earlier_call,
        vec![Message::user("hi")],
        &mut ledger,
        &unseen,
        &no_cancel,
        |_| {},
    )
    .await;

    let client = client(fake, &settings);
    let call = ModelCall {
        client: &client,
        ..earlier_call
    };
    let events = Recorder::default();
    let done = compact_when_due(
        &call,
        history,
        Then::AwaitUser,
        &mut ledger,
        &events,
        &no_cancel,
    )
    .await;
    (done, events)
}

#[tokio::test]
async fn an_automatic_compaction_is_announced_before_the_summary_is_asked_for() {
    let fake = FakeProvider::new();
    fake.reply(
        Reply::new()
            .usage(Usage {
                input: 300,
                output: 20,
                ..Usage::default()
            })
            .text("The user asked about a.txt."),
    );
    let mut history = conversation();

    let (done, events) = run_when_due(&fake, &mut history, 90_000).await;

    assert!(matches!(
        done,
        Automatic::Done(Compaction { replaced: 4, .. })
    ));
    assert_eq!(
        events.lines(),
        [
            "notice the context window is nearly full: summarising the conversation",
            "usage 320",
            "notice conversation compacted: 4 messages summarised",
        ]
    );
    assert_eq!(history.len(), 3);
}

#[tokio::test]
async fn nothing_is_announced_when_no_summary_will_be_asked_for() {
    // The window is not nearly full.
    let fake = FakeProvider::new();
    let mut history = conversation();
    let (done, events) = run_when_due(&fake, &mut history, 50_000).await;
    assert_eq!(done, Automatic::NotNeeded);
    assert!(events.lines().is_empty());

    // It is, but there is no conversation yet that a summary could replace.
    let fake = FakeProvider::new();
    let mut history = vec![Message::system("be brief"), Message::user("hello")];
    let (done, events) = run_when_due(&fake, &mut history, 90_000).await;
    assert_eq!(done, Automatic::NotNeeded);
    assert!(events.lines().is_empty());
    assert!(fake.requests().is_empty());

    // It is, and a remote agent keeps the conversation.
    let fake = FakeProvider::new().with_own_tools();
    let mut history = conversation();
    let (done, events) = run_when_due(&fake, &mut history, 90_000).await;
    assert_eq!(done, Automatic::NotNeeded);
    assert!(events.lines().is_empty());
    assert_eq!(history, conversation());
}

#[tokio::test]
async fn an_automatic_compaction_that_fails_says_so_and_changes_nothing() {
    let fake = FakeProvider::new();
    fake.reply(
        Reply::new()
            .text("First I will look at the file again.")
            .tool_call("call_9", "read_file", "{}"),
    );
    let mut history = conversation();

    let (done, events) = run_when_due(&fake, &mut history, 90_000).await;

    assert_eq!(done, Automatic::Failed);
    assert_eq!(
        events.lines(),
        [
            "notice the context window is nearly full: summarising the conversation",
            "notice could not compact the conversation: the model wrote no usable summary (it \
             called a tool instead)",
        ]
    );
    assert_eq!(history, conversation());
}
