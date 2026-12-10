use std::path::PathBuf;
use std::sync::Arc;

use gpterminal_ai::fake::{FakeProvider, Reply};
use gpterminal_ai::{AiError, ApiError, ChatRequest, Image, Part, StopReason, StreamEvent, Usage};
use gpterminal_core::Paths;
use gpterminal_core::session::PlanStatus;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;
use crate::events::testing::{FakeToolbox, Recorder, clock, settings, settings_from, setup, tool};
use crate::prompts::{CONTINUE_RUN, PLAN_APPROVED};

fn engine(mode: Mode, fake: &FakeProvider, toolbox: &Arc<FakeToolbox>) -> Engine {
    Engine::new(mode, setup(fake, &settings(), Some(toolbox.clone())))
}

async fn send(engine: &mut Engine, text: &str) -> (TurnReport, Recorder) {
    let events = Recorder::default();
    let report = engine.send(text, &events, &CancellationToken::new()).await;
    (report, events)
}

async fn run(agent: &mut Agent) -> (TurnReport, Recorder) {
    let events = Recorder::default();
    let report = agent.run(&events, &CancellationToken::new()).await;
    (report, events)
}

fn roles(messages: &[Message]) -> Vec<&'static str> {
    messages
        .iter()
        .map(|message| message.role.as_str())
        .collect()
}

fn shown(engine: &Engine) -> Vec<(&str, &str)> {
    engine
        .transcript()
        .iter()
        .map(|entry| (entry.role.as_str(), entry.content.as_str()))
        .collect()
}

fn last_text(request: &ChatRequest) -> String {
    request.messages.last().unwrap().text().into_owned()
}

fn store() -> (TempDir, SessionStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = SessionStore::new(&Paths::at(dir.path()), clock());
    (dir, store)
}

/// Puts a session file in place as another program wrote it.
fn stored_by_3x(dir: &TempDir, name: &str, json: &Value) {
    let sessions = Paths::at(dir.path()).sessions_dir();
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(
        sessions.join(format!("{name}.json")),
        serde_json::to_vec_pretty(json).unwrap(),
    )
    .unwrap();
}

fn raw(store: &SessionStore, name: &str) -> Value {
    serde_json::from_str(&store.read_raw(name).unwrap()).unwrap()
}

fn unauthorized() -> AiError {
    ApiError::new(ProviderKind::OpenAi, 401, "bad key").into()
}

#[tokio::test]
async fn a_message_is_answered_and_both_are_kept() {
    let fake = FakeProvider::new();
    let toolbox = FakeToolbox::new();
    let mut engine = engine(Mode::Chat, &fake, &toolbox);
    fake.reply(Reply::new().text("Hello there."));

    let (report, events) = send(&mut engine, "hi").await;

    assert_eq!(report.end, TurnEnd::Complete);
    assert_eq!(report.text, "Hello there.");
    assert_eq!(report.rounds, 1);
    assert_eq!(roles(engine.history()), ["system", "user", "assistant"]);
    assert_eq!(
        shown(&engine),
        [("user", "hi"), ("assistant", "Hello there.")]
    );
    assert_eq!(engine.transcript()[0].timestamp, "12:00");
    assert_eq!(events.lines(), ["text Hello there.", "finished complete"]);
    assert_eq!(toolbox.turns(), 1);
    assert!(
        engine.history()[0]
            .text()
            .starts_with("You are GPTerminal,")
    );
}

#[tokio::test]
async fn the_system_prompt_and_the_tools_do_not_change_between_turns() {
    let fake = FakeProvider::new();
    let toolbox = FakeToolbox::new();
    let mut engine = engine(Mode::Code, &fake, &toolbox);
    fake.reply(Reply::new().tool_call("call_1", "read_file", "{}"));
    fake.reply(Reply::new().text("Read it."));
    fake.reply(Reply::new().text("Yes."));

    send(&mut engine, "read a.txt").await;
    send(&mut engine, "sure?").await;

    let requests = fake.requests();
    assert_eq!(requests.len(), 3);
    let prompt = &requests[0].messages[0];
    assert!(prompt.text().starts_with("You are GPTCode,"));
    for request in &requests {
        assert_eq!(&request.messages[0], prompt);
        assert_eq!(
            request.tools,
            [tool("read_file"), tool("run_command"), tool("write_file")]
        );
        assert_eq!(request.session, requests[0].session);
        assert_eq!(request.model, "test-model");
    }
    // The history only grows: each request starts with the one before.
    assert_eq!(requests[2].messages[..4], requests[1].messages[..]);
    assert_eq!(toolbox.turns(), 2);
}

#[tokio::test]
async fn a_turn_that_fails_before_any_answer_is_taken_back_out_of_the_history() {
    let fake = FakeProvider::new();
    let toolbox = FakeToolbox::new();
    let mut engine = engine(Mode::Chat, &fake, &toolbox);
    fake.reply(Reply::failure(unauthorized()));
    fake.reply(Reply::new().text("Now it works."));

    let (report, events) = send(&mut engine, "hi").await;

    assert_eq!(report.end, TurnEnd::Failed(unauthorized()));
    assert!(!report.stored);
    assert_eq!(roles(engine.history()), ["system"]);
    assert_eq!(events.lines(), ["finished error"]);
    assert_eq!(shown(&engine)[0], ("user", "hi"));
    assert!(
        shown(&engine)[1]
            .1
            .starts_with("failed: openai API error 401")
    );

    // Sent again, the message is in the request once.
    send(&mut engine, "hi").await;
    assert_eq!(roles(&fake.requests()[1].messages), ["system", "user"]);
}

#[tokio::test]
async fn a_cancelled_turn_keeps_what_was_said_and_marks_it() {
    let fake = FakeProvider::new();
    let toolbox = FakeToolbox::new();
    let mut engine = engine(Mode::Chat, &fake, &toolbox);
    fake.reply(Reply::new().text("The first half").hangs());
    let cancel = CancellationToken::new();
    let events = Recorder::cancelling_on_text(&cancel);

    let report = engine.send("explain", &events, &cancel).await;

    assert_eq!(report.end, TurnEnd::Cancelled);
    assert_eq!(report.text, "The first half");
    assert_eq!(roles(engine.history()), ["system", "user", "assistant"]);
    assert_eq!(
        shown(&engine),
        [
            ("user", "explain"),
            ("assistant", "The first half"),
            ("system", "cancelled"),
        ]
    );
    assert_eq!(events.lines().last().unwrap(), "finished canceled");
}

#[tokio::test]
async fn a_stopped_turn_is_marked_in_the_transcript_with_the_reason() {
    let fake = FakeProvider::new();
    let toolbox = FakeToolbox::new();
    let mut engine = engine(Mode::Chat, &fake, &toolbox);
    fake.reply(
        Reply::new()
            .text("It goes")
            .stops_with(StopReason::MaxTokens),
    );

    let (report, _) = send(&mut engine, "explain").await;

    assert_eq!(report.end.as_str(), "stopped");
    assert_eq!(
        shown(&engine)[1..],
        [
            ("assistant", "It goes"),
            ("system", "output cut at the token limit"),
        ]
    );
}

#[tokio::test]
async fn a_turn_that_fails_in_a_later_round_keeps_what_the_model_had_said() {
    let fake = FakeProvider::new();
    let toolbox = FakeToolbox::new();
    let mut engine = engine(Mode::Code, &fake, &toolbox);
    fake.reply(
        Reply::new()
            .text("I found the bug in parser.rs and will fix it now.")
            .tool_call("call_1", "write_file", r#"{"path":"a","content":"b"}"#),
    );
    fake.reply(Reply::failure(
        ApiError::new(ProviderKind::OpenAi, 400, "bad request").into(),
    ));

    let (report, _) = send(&mut engine, "fix it").await;

    assert_eq!(report.end.as_str(), "error");
    assert_eq!(report.rounds, 2);
    assert!(report.stored);
    // The call that failed said nothing, so the report has no text; the
    // transcript still has what was shown before it.
    assert_eq!(report.text, "");
    let shown = shown(&engine);
    assert_eq!(
        shown[..2],
        [
            ("user", "fix it"),
            (
                "assistant",
                "I found the bug in parser.rs and will fix it now."
            ),
        ]
    );
    assert_eq!(shown[2].0, "system");
    assert!(shown[2].1.starts_with("failed: openai API error 400"));
    assert_eq!(shown.len(), 3);
}

#[tokio::test]
async fn a_turn_cancelled_in_a_later_round_keeps_what_the_model_had_said() {
    let fake = FakeProvider::new();
    let toolbox = FakeToolbox::new();
    let mut engine = engine(Mode::Code, &fake, &toolbox);
    let cancel = CancellationToken::new();
    toolbox.cancels_during("run_command", &cancel);
    fake.reply(
        Reply::new()
            .text("Reading the file first.")
            .tool_call("call_1", "read_file", "{}"),
    );
    // A round without a word: only a call, and the user cancels during it.
    fake.reply(Reply::new().tool_call("call_2", "run_command", r#"{"command":"make"}"#));

    let report = engine.send("build it", &Recorder::default(), &cancel).await;

    assert_eq!(report.end, TurnEnd::Cancelled);
    assert_eq!(
        shown(&engine),
        [
            ("user", "build it"),
            ("assistant", "Reading the file first."),
            ("system", "cancelled"),
        ]
    );
    // Both rounds are in the history, each call with its result.
    assert_eq!(
        roles(engine.history()),
        ["system", "user", "assistant", "tool", "assistant", "tool"]
    );
}

#[tokio::test]
async fn a_blank_message_is_not_sent() {
    let fake = FakeProvider::new();
    let toolbox = FakeToolbox::new();
    let mut engine = engine(Mode::Chat, &fake, &toolbox);

    for blank in ["", " \n\t"] {
        let (report, events) = send(&mut engine, blank).await;

        assert_eq!(report.end, TurnEnd::EmptyMessage);
        // A client that sent it is told that it made an error.
        assert_eq!(report.end.as_str(), "error");
        assert_eq!(report.rounds, 0);
        assert!(!report.stored);
        assert_eq!(events.lines(), ["finished error"]);
    }
    assert!(fake.requests().is_empty());
    assert_eq!(roles(engine.history()), ["system"]);
    assert!(engine.transcript().is_empty());
    assert_eq!(toolbox.turns(), 0);

    // A picture without words is a message.
    fake.reply(Reply::new().text("A cat."));
    let picture = Content::Parts(vec![Part::Image(Image::from_url(
        "https://example.invalid/cat.png",
    ))]);
    let report = engine
        .send(picture, &Recorder::default(), &CancellationToken::new())
        .await;
    assert_eq!(report.end, TurnEnd::Complete);
    assert_eq!(fake.requests().len(), 1);

    // An agent without an objective has nothing to send either.
    let options = AgentOptions {
        max_steps: 3,
        auto_approve: false,
    };
    let mut agent = Agent::start("  ", options, setup(&fake, &settings(), None));
    let (report, _) = run(&mut agent).await;
    assert_eq!(report.end, TurnEnd::EmptyMessage);
    assert!(!agent.is_completed());
    assert_eq!(fake.requests().len(), 1);
}

#[tokio::test]
async fn a_dropped_turn_leaves_a_history_the_next_request_can_carry() {
    let (_dir, store) = store();
    let fake = FakeProvider::new();
    let toolbox = FakeToolbox::new();
    let mut engine = engine(Mode::Code, &fake, &toolbox);
    let begun = toolbox.hangs_during("run_command");
    fake.reply(
        Reply::new()
            .tool_call("call_1", "run_command", r#"{"command":"make"}"#)
            .tool_call("call_2", "run_command", r#"{"command":"make test"}"#),
    );
    fake.reply(Reply::new().text("Nothing was built."));

    {
        let events = Recorder::default();
        let cancel = CancellationToken::new();
        tokio::select! {
            _ = engine.send("build", &events, &cancel) => panic!("the tool never returns"),
            () = begun.notified() => {}
        }
    }

    // Saved as it stands, the session is one a provider accepts.
    engine.name_session("dropped");
    engine.save(&store).unwrap();
    assert_eq!(
        roles(engine.history()),
        ["system", "user", "assistant", "tool", "tool"]
    );
    send(&mut engine, "what happened?").await;
    let request = &fake.requests()[1];
    assert_eq!(
        roles(&request.messages),
        ["system", "user", "assistant", "tool", "tool", "user"]
    );
    for (result, call) in request.messages[3..5].iter().zip(["call_1", "call_2"]) {
        assert_eq!(result.tool_call_id.as_deref(), Some(call));
        assert!(result.is_error);
        assert_eq!(
            result.text(),
            "Error: the turn was abandoned before this call had a result."
        );
    }
}

#[tokio::test]
async fn another_model_starts_without_the_old_models_reasoning_state() {
    let fake = FakeProvider::new().with_kind(ProviderKind::Anthropic);
    let toolbox = FakeToolbox::new();
    let mut engine = engine(Mode::Chat, &fake, &toolbox);
    for _ in 0..3 {
        fake.reply(
            Reply::new()
                .event(StreamEvent::ProviderState(json!({"blocks": ["thought"]})))
                .text("Answer."),
        );
    }

    send(&mut engine, "one").await;
    assert!(engine.history()[2].provider_state.is_some());

    // Neither an empty name nor the same model changes anything.
    engine.set_model("  ");
    engine.set_model("test-model");
    assert!(engine.history()[2].provider_state.is_some());

    engine.set_model("other-model");
    engine.set_effort(Effort::High);
    assert_eq!(engine.settings().model(), "other-model");
    assert!(engine.history()[2].provider_state.is_none());

    send(&mut engine, "two").await;
    let second = &fake.requests()[1];
    assert_eq!(second.model, "other-model");
    assert_eq!(second.effort, Effort::High);
    assert_eq!(second.messages[2].state_for(ProviderKind::Anthropic), None);
    // What the new model produced is kept as usual.
    assert!(engine.history()[4].provider_state.is_some());
}

#[tokio::test]
async fn a_new_approval_mode_changes_the_tools_offered_and_the_prompt() {
    let fake = FakeProvider::new();
    let toolbox = FakeToolbox::new();
    let mut engine = engine(Mode::Code, &fake, &toolbox);
    assert_eq!(engine.tools().len(), 3);
    assert!(!engine.history()[0].text().contains("plan mode"));

    engine.set_approval_mode(ApprovalMode::Plan);

    assert_eq!(engine.tools(), [tool("read_file")]);
    assert!(engine.history()[0].text().contains("plan mode"));
    assert_eq!(roles(engine.history()), ["system"]);

    fake.reply(Reply::new().tool_call("call_1", "read_file", "{}"));
    fake.reply(Reply::new().text("Here is the plan."));
    send(&mut engine, "plan it").await;
    assert_eq!(fake.requests()[0].tools, [tool("read_file")]);
    assert_eq!(toolbox.modes(), [ApprovalMode::Plan]);

    engine.set_approval_mode(ApprovalMode::Yolo);
    assert_eq!(engine.tools().len(), 3);
    assert!(
        engine.history()[0]
            .text()
            .contains("run without asking the user")
    );
    // The conversation itself is untouched.
    assert_eq!(
        roles(engine.history()),
        ["system", "user", "assistant", "tool", "assistant"]
    );
}

#[tokio::test]
async fn reasoning_state_does_not_outlive_the_prompt_and_tools_it_was_made_under() {
    let fake = FakeProvider::new().with_kind(ProviderKind::Anthropic);
    let toolbox = FakeToolbox::new();
    let mut engine = engine(Mode::Code, &fake, &toolbox);
    for _ in 0..2 {
        fake.reply(
            Reply::new()
                .event(StreamEvent::ProviderState(json!({"blocks": ["thought"]})))
                .text("Answer."),
        );
    }
    send(&mut engine, "one").await;
    assert!(engine.history()[2].provider_state.is_some());

    // The same mode, and a client that changes nothing: the beginning of
    // the next request is the one the state was made under.
    engine.set_approval_mode(ApprovalMode::Default);
    let settings = settings();
    engine.reconnect(crate::events::testing::client(&fake, &settings), settings);
    assert!(engine.history()[2].provider_state.is_some());

    // Another mode means other tools and another prompt. Anthropic rejects
    // a thinking block that comes back under either.
    engine.set_approval_mode(ApprovalMode::Plan);
    assert!(engine.history()[2].provider_state.is_none());

    send(&mut engine, "two").await;
    let second = &fake.requests()[1];
    assert_eq!(second.tools, [tool("read_file")]);
    assert_eq!(second.messages[2].state_for(ProviderKind::Anthropic), None);
    assert!(engine.history()[4].provider_state.is_some());
}

#[tokio::test]
async fn a_resumed_session_does_not_replay_its_stored_reasoning_state() {
    let (_dir, store) = store();
    let fake = FakeProvider::new().with_kind(ProviderKind::Anthropic);
    let toolbox = FakeToolbox::new();
    let old = settings_from("model: old-model\n");
    let mut engine = Engine::new(Mode::Chat, setup(&fake, &old, Some(toolbox.clone())));
    fake.reply(
        Reply::new()
            .event(StreamEvent::ProviderState(json!({"blocks": ["thought"]})))
            .text("Answer."),
    );
    fake.reply(Reply::new().text("Again."));
    send(&mut engine, "one").await;
    engine.name_session("thoughts");
    engine.save(&store).unwrap();
    assert!(raw(&store, "thoughts")["chat"]["history"][2]["provider_state"].is_object());

    // The file names neither the model nor the tools the state was made
    // with, and the prompt is a new one.
    let new = settings_from("model: new-model\n");
    let session = store.load::<Message>("thoughts").unwrap();
    let mut resumed = Engine::resume(session, setup(&fake, &new, Some(toolbox))).unwrap();
    assert!(resumed.history()[2].provider_state.is_none());

    send(&mut resumed, "two").await;
    let request = &fake.requests()[1];
    assert_eq!(request.model, "new-model");
    assert_eq!(request.messages[2].text(), "Answer.");
    assert_eq!(request.messages[2].state_for(ProviderKind::Anthropic), None);
}

#[tokio::test]
async fn a_conversation_is_saved_and_resumed_as_it_was() {
    let (dir, store) = store();
    let fake = FakeProvider::new();
    let toolbox = FakeToolbox::new();
    let mut engine = engine(Mode::Chat, &fake, &toolbox);
    fake.reply(Reply::new().text("Looking.").tool_call(
        "call_1",
        "read_file",
        r#"{"path":"a.txt"}"#,
    ));
    fake.reply(Reply::new().text("It is empty."));
    send(&mut engine, "what is in a.txt?").await;

    assert!(matches!(engine.save(&store), Err(SaveError::Unnamed)));
    engine.name_session("my chat");
    engine.save(&store).unwrap();
    assert_eq!(engine.session_name(), Some("my_chat"));

    let file = raw(&store, "my_chat");
    assert_eq!(file["kind"], "chat");
    assert_eq!(file["name"], "my_chat");
    assert_eq!(file["requested_name"], "my chat");
    assert_eq!(file["schema_version"], 1);
    assert!(file.get("openclaw_session_key").is_none());
    assert_eq!(
        file["chat"]["transcript"][1],
        json!({
            "role": "assistant",
            "content": "It is empty.",
            "timestamp": "12:00",
            "created_at": "2026-12-09T12:00:00Z",
        })
    );
    assert_eq!(
        file["chat"]["history"][2],
        json!({
            "role": "assistant",
            "content": "Looking.",
            "tool_calls": [{
                "id": "call_1",
                "type": "function",
                "function": {"name": "read_file", "arguments": "{\"path\":\"a.txt\"}"},
            }],
        })
    );
    assert_eq!(
        file["chat"]["history"][3],
        json!({
            "role": "tool",
            "content": "ran read_file",
            "name": "read_file",
            "tool_call_id": "call_1",
        })
    );

    let session = store
        .open::<Message>("my chat", SessionKind::Chat)
        .unwrap()
        .unwrap();
    let mut resumed = Engine::resume(session, setup(&fake, &settings(), Some(toolbox))).unwrap();
    assert_eq!(resumed.mode(), &Mode::Chat);
    assert_eq!(resumed.history(), engine.history());
    assert_eq!(resumed.transcript(), engine.transcript());
    assert_eq!(resumed.session_name(), Some("my_chat"));

    fake.reply(Reply::new().text("Yes, empty."));
    send(&mut resumed, "sure?").await;
    assert_eq!(fake.requests()[2].messages.len(), 6);
    resumed.save(&store).unwrap();
    let again = raw(&store, "my_chat");
    assert_eq!(again["created_at"], file["created_at"]);
    assert_eq!(again["requested_name"], "my chat");
    assert_eq!(again["chat"]["history"].as_array().unwrap().len(), 7);
    drop(dir);
}

#[tokio::test]
async fn a_code_session_of_3x_is_resumed_under_a_current_system_prompt() {
    let (dir, store) = store();
    stored_by_3x(
        &dir,
        "wire_demo",
        &json!({
            "kind": "code",
            "name": "wire_demo",
            "updated_at": "2026-12-09T08:18:23.769228Z",
            "chat": {
                "transcript": null,
                "history": [
                    {"role": "system", "content": "You are GPTCode, running inside a Linux terminal."},
                    {"role": "user", "content": "cmd please"},
                    {"role": "assistant", "content": "I will run it.",
                     "tool_calls": [{"id": "call_1", "type": "function",
                        "function": {"name": "run_command", "arguments": "{\"command\": \"touch created.txt\"}"}}]},
                    {"role": "tool", "content": "Command: touch created.txt\nExit code: 0\nOutput:\n(no output)",
                     "name": "run_command", "tool_call_id": "call_1"},
                    {"role": "assistant", "content": "Done."}
                ]
            }
        }),
    );
    let fake = FakeProvider::new();
    let session = store
        .open::<Message>("wire_demo", SessionKind::Code)
        .unwrap()
        .unwrap();

    let mut engine =
        Engine::resume(session, setup(&fake, &settings(), Some(FakeToolbox::new()))).unwrap();

    assert_eq!(engine.mode(), &Mode::Code);
    assert!(engine.transcript().is_empty());
    assert_eq!(
        roles(engine.history()),
        ["system", "user", "assistant", "tool", "assistant"]
    );
    let prompt = engine.history()[0].text();
    assert!(prompt.contains("running in a terminal on TestOS 1.0"));
    assert!(!prompt.contains("Linux"));
    let call = &engine.history()[2].tool_calls[0];
    assert_eq!(
        (
            call.id.as_str(),
            call.name.as_str(),
            call.arguments.as_str()
        ),
        (
            "call_1",
            "run_command",
            "{\"command\": \"touch created.txt\"}"
        )
    );
    assert_eq!(engine.history()[3].tool_call_id.as_deref(), Some("call_1"));

    fake.reply(Reply::new().text("It is there."));
    send(&mut engine, "check").await;
    assert_eq!(fake.requests()[0].messages.len(), 6);

    // Saved again, the file is still one 3.x reads, and gains a transcript.
    engine.save(&store).unwrap();
    let file = raw(&store, "wire_demo");
    assert_eq!(file["kind"], "code");
    assert_eq!(file["chat"]["transcript"].as_array().unwrap().len(), 2);
    assert_eq!(file["chat"]["history"][3]["name"], "run_command");
}

#[tokio::test]
async fn a_stored_history_that_providers_would_reject_is_made_valid() {
    let (dir, store) = store();
    stored_by_3x(
        &dir,
        "damaged",
        &json!({
            "kind": "chat",
            "name": "damaged",
            "chat": {
                "transcript": [{"role": "user", "content": "go", "timestamp": "09:15"}],
                "history": [
                    {"role": "user", "content": "go"},
                    {"role": "assistant"},
                    {"role": "tool", "content": "answers nothing", "tool_call_id": "call_0"},
                    {"role": "assistant", "tool_calls": [
                        {"id": "call_1", "type": "function", "function": {"name": "read_file", "arguments": "{}"}},
                        {"id": "call_2", "type": "function", "function": {"name": "glob", "arguments": "{}"}}
                    ]},
                    {"role": "tool", "content": "two files", "name": "glob", "tool_call_id": "call_2"},
                    {"role": "user", "content": "and?"}
                ]
            }
        }),
    );
    let session = store.load::<Message>("damaged").unwrap();

    let engine = Engine::resume(
        session,
        setup(&FakeProvider::new(), &settings(), Some(FakeToolbox::new())),
    )
    .unwrap();

    let history = engine.history();
    assert_eq!(
        roles(history),
        ["system", "user", "assistant", "tool", "tool", "user"]
    );
    // Every call has its result, in the order of the calls.
    assert_eq!(history[3].tool_call_id.as_deref(), Some("call_1"));
    assert!(history[3].is_error);
    assert_eq!(
        history[3].text(),
        "Error: no result was recorded for this call."
    );
    assert_eq!(history[4].text(), "two files");
    assert_eq!(shown(&engine), [("user", "go")]);
}

#[tokio::test]
async fn a_session_of_another_kind_is_not_resumed_as_a_conversation() {
    let (dir, store) = store();
    stored_by_3x(
        &dir,
        "ag",
        &json!({"kind": "agent", "name": "ag", "agent": {"objective": "x", "messages": []}}),
    );
    stored_by_3x(&dir, "talk", &json!({"kind": "chat", "name": "talk"}));
    let fake = FakeProvider::new();

    let error = Engine::resume(
        store.load::<Message>("ag").unwrap(),
        setup(&fake, &settings(), None),
    )
    .err()
    .unwrap();
    assert_eq!(
        error.to_string(),
        "session \"ag\" is of kind `agent` and cannot be continued as a conversation"
    );

    let error = Agent::resume(
        store.load::<Message>("talk").unwrap(),
        0,
        setup(&fake, &settings(), None),
    )
    .err()
    .unwrap();
    assert_eq!(
        error,
        ResumeError::WrongKind {
            name: "talk".to_owned(),
            kind: SessionKind::Chat,
            wanted: "an agent run"
        }
    );
}

#[tokio::test]
async fn the_unnamed_chat_continues_from_what_was_shown() {
    let fake = FakeProvider::new();
    let shown_before = vec![
        TranscriptMessage::new("user", "how much disk is free?", &clock()),
        TranscriptMessage::new("assistant", "Run `df -h`.", &clock()),
        TranscriptMessage::new("system", "cancelled", &clock()),
        TranscriptMessage::new("assistant", " ", &clock()),
    ];

    let mut engine = Engine::with_transcript(
        Mode::Chat,
        shown_before.clone(),
        setup(&fake, &settings(), None),
    );

    assert_eq!(roles(engine.history()), ["system", "user", "assistant"]);
    assert_eq!(engine.transcript(), shown_before);
    fake.reply(Reply::new().text("In human-readable units."));
    send(&mut engine, "and -h?").await;
    assert_eq!(
        roles(&fake.requests()[0].messages),
        ["system", "user", "assistant", "user"]
    );
}

#[tokio::test]
async fn the_unnamed_chat_does_not_get_a_message_back_that_was_taken_out() {
    let fake = FakeProvider::new();
    let mut engine = Engine::new(Mode::Chat, setup(&fake, &settings(), None));
    fake.reply(Reply::failure(unauthorized()));
    fake.reply(Reply::new().text("4"));
    send(&mut engine, "what is 2+2").await;
    send(&mut engine, "what is 2+2").await;
    assert_eq!(roles(engine.history()), ["system", "user", "assistant"]);
    assert_eq!(shown(&engine).len(), 4);

    // The next process knows the conversation by what was shown only.
    let rebuilt = Engine::with_transcript(
        Mode::Chat,
        engine.transcript().to_vec(),
        setup(&fake, &settings(), None),
    );

    assert_eq!(rebuilt.history(), engine.history());
    assert_eq!(rebuilt.transcript(), engine.transcript());
}

#[test]
fn a_transcript_stands_for_the_messages_that_stayed_in_the_history() {
    let entry = |role: &str, content: &str| TranscriptMessage::new(role, content, &clock());
    let texts = |transcript: &[TranscriptMessage]| -> Vec<String> {
        spoken(transcript)
            .iter()
            .map(|message| format!("{}: {}", message.role, message.text()))
            .collect()
    };

    // A turn that broke off after the assistant had spoken stayed.
    assert_eq!(
        texts(&[
            entry("user", "explain"),
            entry("assistant", "The first half"),
            entry("system", "cancelled"),
            entry("user", "go on"),
        ]),
        ["user: explain", "assistant: The first half", "user: go on"]
    );
    // The line about a compaction stands between a message and its answer
    // and takes nothing back.
    assert_eq!(
        texts(&[
            entry("user", "and now?"),
            entry("system", "conversation compacted: 8 messages summarised"),
            entry("assistant", "Now this."),
        ]),
        ["user: and now?", "assistant: Now this."]
    );
    // Content put before the model without a turn has no mark after it.
    assert_eq!(
        texts(&[
            entry("user", "[added file a.txt]"),
            entry("user", "what is in it?"),
            entry("system", "failed: network error: reset"),
            entry("user", "what is in it?"),
            entry("assistant", "A list."),
        ]),
        [
            "user: [added file a.txt]",
            "user: what is in it?",
            "assistant: A list."
        ]
    );
    // The last turn failed and nothing came after it.
    assert_eq!(
        texts(&[
            entry("user", "hi"),
            entry("assistant", "Hello."),
            entry("user", "more"),
            entry("system", "cancelled"),
        ]),
        ["user: hi", "assistant: Hello."]
    );
}

#[tokio::test]
async fn clearing_starts_over_with_a_new_conversation_key() {
    let fake = FakeProvider::new();
    let toolbox = FakeToolbox::new();
    let mut engine = engine(Mode::Chat, &fake, &toolbox);
    fake.reply(
        Reply::new()
            .usage(Usage {
                input: 10,
                output: 2,
                ..Usage::default()
            })
            .text("One."),
    );
    fake.reply(Reply::new().text("Two."));
    send(&mut engine, "first").await;

    engine.clear();

    assert_eq!(roles(engine.history()), ["system"]);
    assert!(engine.transcript().is_empty());
    assert_eq!(engine.context().used, 0);
    // What was spent stays spent.
    assert_eq!(engine.usage().calls, 1);
    send(&mut engine, "second").await;
    let requests = fake.requests();
    assert_eq!(roles(&requests[1].messages), ["system", "user"]);
    assert_ne!(requests[0].session, requests[1].session);
    assert_eq!(requests[0].messages[0], requests[1].messages[0]);
}

#[tokio::test]
async fn attached_content_and_an_undo_reach_the_model_as_messages() {
    let fake = FakeProvider::new();
    let toolbox = FakeToolbox::new();
    let mut engine = engine(Mode::Code, &fake, &toolbox);

    engine.attach("Here is a.txt:\n\nhello", "[added file a.txt]");
    assert_eq!(roles(engine.history()), ["system", "user"]);
    assert_eq!(engine.history()[1].text(), "Here is a.txt:\n\nhello");
    assert_eq!(shown(&engine), [("user", "[added file a.txt]")]);

    toolbox.restores(&["src/a.rs", "b.txt"]);
    let restored = engine.undo().unwrap();
    assert_eq!(
        restored,
        Undo::Restored(vec![PathBuf::from("src/a.rs"), PathBuf::from("b.txt")])
    );
    assert!(
        engine.history()[2]
            .text()
            .ends_with("back to what they were before: src/a.rs, b.txt]")
    );

    // Nothing left to undo: nothing is said.
    assert_eq!(engine.undo().unwrap(), Undo::Restored(Vec::new()));
    assert_eq!(engine.history().len(), 3);

    // Nothing was put back either when a file changed since it was written.
    toolbox.finds_changed(&["notes.txt"]);
    assert_eq!(
        engine.undo().unwrap(),
        Undo::Changed(vec![PathBuf::from("notes.txt")])
    );
    assert_eq!(engine.history().len(), 3);
}

#[tokio::test]
async fn compacting_replaces_the_history_and_says_so_in_the_transcript() {
    let fake = FakeProvider::new();
    let toolbox = FakeToolbox::new();
    let mut engine = engine(Mode::Code, &fake, &toolbox);
    let events = Recorder::default();
    let cancel = CancellationToken::new();

    assert_eq!(
        engine.compact(&events, &cancel).await,
        Err(CompactError::NothingToCompact)
    );

    fake.reply(Reply::new().text("It prints hello."));
    fake.reply(Reply::new().text("The user asked what main.rs does: it prints hello."));
    send(&mut engine, "what does main.rs do?").await;
    let prompt = engine.history()[0].clone();

    let done = engine.compact(&events, &cancel).await.unwrap();

    assert_eq!(done.replaced, 2);
    assert_eq!(roles(engine.history()), ["system", "user", "assistant"]);
    assert_eq!(engine.history()[0], prompt);
    assert_eq!(
        engine.history()[2].text(),
        "The user asked what main.rs does: it prints hello."
    );
    assert_eq!(
        shown(&engine),
        [
            ("user", "what does main.rs do?"),
            ("assistant", "It prints hello."),
            ("system", "conversation compacted: 2 messages summarised"),
        ]
    );
}

#[tokio::test]
async fn a_nearly_full_window_is_compacted_before_the_next_message() {
    let fake = FakeProvider::new();
    let settings = settings_from("model: test-model\nauto_compact: true\n");
    let mut engine = Engine::new(Mode::Chat, setup(&fake, &settings, None));
    fake.reply(
        Reply::new()
            .usage(Usage {
                input: 90_000,
                output: 500,
                ..Usage::default()
            })
            .text("A long answer."),
    );
    fake.reply(Reply::new().text("We talked at length."));
    fake.reply(Reply::new().text("Short answer."));

    send(&mut engine, "a long question").await;
    assert_eq!(engine.context().percent(), 90);
    let (report, events) = send(&mut engine, "a short question").await;

    assert_eq!(report.end, TurnEnd::Complete);
    assert_eq!(
        events.lines(),
        [
            "notice the context window is nearly full: summarising the conversation",
            "notice conversation compacted: 2 messages summarised",
            "text Short answer.",
            "finished complete",
        ]
    );
    assert_eq!(
        shown(&engine)[2..],
        [
            ("user", "a short question"),
            ("system", "conversation compacted: 2 messages summarised"),
            ("assistant", "Short answer."),
        ]
    );
    let requests = fake.requests();
    assert!(last_text(&requests[1]).starts_with("Write a summary of this conversation"));
    assert_eq!(
        roles(&requests[2].messages),
        ["system", "user", "assistant", "user"]
    );
    assert_eq!(requests[2].messages[2].text(), "We talked at length.");
    assert_eq!(last_text(&requests[2]), "a short question");
}

#[tokio::test]
async fn a_compaction_in_the_middle_of_a_turn_is_in_the_transcript_too() {
    let fake = FakeProvider::new();
    let toolbox = FakeToolbox::new();
    let settings = settings_from("model: test-model\nauto_compact: true\n");
    let mut engine = Engine::new(Mode::Code, setup(&fake, &settings, Some(toolbox)));
    fake.reply(
        Reply::new()
            .usage(Usage {
                input: 90_000,
                ..Usage::default()
            })
            .tool_call("call_1", "read_file", "{}"),
    );
    fake.reply(Reply::new().text("The user wants it built; the file is read."));
    fake.reply(Reply::new().text("All done."));

    let (report, _) = send(&mut engine, "go").await;

    assert_eq!(report.end, TurnEnd::Complete);
    assert_eq!(
        shown(&engine),
        [
            ("user", "go"),
            ("system", "conversation compacted: 3 messages summarised"),
            ("assistant", "All done."),
        ]
    );
}

#[tokio::test]
async fn a_remote_agent_gets_no_prompt_and_no_tools_but_one_key_per_conversation() {
    let (dir, store) = store();
    let fake = FakeProvider::new()
        .with_kind(ProviderKind::OpenClaw)
        .with_own_tools();
    let toolbox = FakeToolbox::new();
    let mut engine = engine(Mode::Chat, &fake, &toolbox);
    assert!(engine.runs_own_tools());
    assert!(engine.history().is_empty());
    assert!(engine.tools().is_empty());
    fake.reply(Reply::new().text("Hello from afar."));
    fake.reply(Reply::new().text("Still here."));
    fake.reply(Reply::new().text("Who are you?"));

    send(&mut engine, "hi").await;
    engine.name_session("remote");
    engine.save(&store).unwrap();

    let first = fake.requests()[0].clone();
    assert_eq!(roles(&first.messages), ["user"]);
    assert!(first.tools.is_empty());
    let key = first.session.clone().unwrap();
    // The time in milliseconds, which the provider marks as this program's.
    assert_eq!(key, "1796817600000");
    assert_eq!(raw(&store, "remote")["openclaw_session_key"], key.as_str());

    // Resumed, the conversation reaches the same remote session.
    let session = store.load::<Message>("remote").unwrap();
    let mut resumed = Engine::resume(session, setup(&fake, &settings(), Some(toolbox))).unwrap();
    send(&mut resumed, "again").await;
    assert_eq!(fake.requests()[1].session, Some(key.clone()));
    assert_eq!(
        roles(resumed.history()),
        ["user", "assistant", "user", "assistant"]
    );

    // A cleared conversation is a new one over there as well.
    resumed.clear();
    send(&mut resumed, "hello?").await;
    assert_ne!(fake.requests()[2].session, Some(key));
    drop(dir);
}

#[tokio::test]
async fn moving_to_a_remote_agent_and_back_rebuilds_prompt_and_tools() {
    let local = FakeProvider::new();
    let remote = FakeProvider::new()
        .with_kind(ProviderKind::OpenClaw)
        .with_own_tools();
    let toolbox = FakeToolbox::new();
    let mut engine = engine(Mode::Chat, &local, &toolbox);
    local.reply(
        Reply::new()
            .event(StreamEvent::ProviderState(json!({"items": []})))
            .text("Hello."),
    );
    send(&mut engine, "hi").await;

    let settings = settings();
    engine.reconnect(
        crate::events::testing::client(&remote, &settings),
        settings.clone(),
    );
    assert_eq!(engine.provider(), ProviderKind::OpenClaw);
    assert_eq!(roles(engine.history()), ["user", "assistant"]);
    assert!(engine.tools().is_empty());
    assert!(engine.history()[1].provider_state.is_none());

    engine.reconnect(crate::events::testing::client(&local, &settings), settings);
    assert_eq!(roles(engine.history()), ["system", "user", "assistant"]);
    assert_eq!(engine.tools().len(), 3);
}

#[tokio::test]
async fn a_template_runs_under_its_own_instructions_and_is_not_saved() {
    let (_dir, store) = store();
    let fake = FakeProvider::new();
    let mode = Mode::Template {
        instructions: "You answer in haiku.".to_owned(),
    };
    let mut engine = Engine::new(mode, setup(&fake, &settings(), None));
    fake.reply(Reply::new().text("Five, seven, five."));

    let (report, _) = send(&mut engine, "the sea").await;

    assert_eq!(report.text, "Five, seven, five.");
    let request = &fake.requests()[0];
    assert!(
        request.messages[0]
            .text()
            .starts_with("You answer in haiku.\n\n[System Context]")
    );
    assert!(request.tools.is_empty());
    engine.name_session("haiku");
    assert_eq!(
        engine.save(&store).unwrap_err().to_string(),
        "a template conversation has no session file"
    );
}

#[tokio::test]
async fn an_agent_works_until_the_model_answers_without_a_tool_call() {
    let (_dir, store) = store();
    let fake = FakeProvider::new();
    let toolbox = FakeToolbox::new();
    let options = AgentOptions {
        max_steps: 0,
        auto_approve: true,
    };
    let mut agent = Agent::start(
        " tidy the logs ",
        options,
        setup(&fake, &settings(), Some(toolbox.clone())),
    );
    assert_eq!(agent.max_steps(), DEFAULT_MAX_STEPS);
    fake.reply(Reply::new().text("Looking first.").tool_call(
        "call_1",
        "run_command",
        r#"{"command":"ls"}"#,
    ));
    fake.reply(Reply::new().text("The logs are tidy: two files removed."));

    let (report, events) = run(&mut agent).await;

    assert_eq!(report.end, TurnEnd::Complete);
    assert!(agent.is_completed());
    assert_eq!(agent.summary(), "The logs are tidy: two files removed.");
    assert_eq!(agent.step_count(), 2);
    assert_eq!(events.lines().last().unwrap(), "finished complete");
    let first = &fake.requests()[0];
    assert!(
        first.messages[0]
            .text()
            .starts_with("You are GPTerminal Agent,")
    );
    assert_eq!(last_text(first), "tidy the logs");

    agent.engine_mut().name_session("logs");
    agent.save(&store).unwrap();
    let file = raw(&store, "logs");
    assert_eq!(file["kind"], "agent");
    let run = &file["agent"];
    assert_eq!(run["objective"], "tidy the logs");
    assert_eq!(run["cwd"], "/work/project");
    assert_eq!(run["auto_approve"], true);
    assert_eq!(run["completed"], true);
    assert_eq!(run["summary"], "The logs are tidy: two files removed.");
    assert_eq!(run["step_count"], 2);
    assert_eq!(run["messages"].as_array().unwrap().len(), 5);
    assert!(run.get("plan").is_none());
    assert!(run.get("plan_approved").is_none());
    assert!(file.get("chat").is_none());
}

#[tokio::test]
async fn the_step_limit_stops_a_run_and_a_resumed_run_gets_a_fresh_allowance() {
    let (_dir, store) = store();
    let fake = FakeProvider::new();
    let toolbox = FakeToolbox::new();
    let options = AgentOptions {
        max_steps: 2,
        auto_approve: false,
    };
    let mut agent = Agent::start(
        "build it",
        options,
        setup(&fake, &settings(), Some(toolbox.clone())),
    );
    for step in 1..=3 {
        fake.reply(Reply::new().tool_call(
            format!("call_{step}"),
            "run_command",
            r#"{"command":"make"}"#,
        ));
    }
    fake.reply(Reply::new().text("Built."));

    let (report, events) = run(&mut agent).await;

    assert_eq!(report.end, TurnEnd::StepLimit { steps: 2 });
    assert!(!agent.is_completed());
    assert_eq!(agent.step_count(), 2);
    // The limit is the run's, and there is no one an agent could ask. A
    // run without a session name has nothing to resume.
    assert!(
        events.lines().contains(
            &"notice stopped after 2 model calls, the step limit of this run (--max-steps)"
                .to_owned()
        ),
        "{:?}",
        events.lines()
    );
    agent.engine_mut().name_session("build");
    agent.save(&store).unwrap();
    assert_eq!(raw(&store, "build")["agent"]["completed"], false);

    // 3.x resumed with the limit already used up and never ran a step.
    let session = store.load::<Message>("build").unwrap();
    let mut resumed = Agent::resume(session, 2, setup(&fake, &settings(), Some(toolbox))).unwrap();
    assert_eq!(resumed.step_count(), 2);
    assert_eq!(resumed.objective(), "build it");
    assert_eq!(resumed.cwd(), "/work/project");
    let (report, _) = run(&mut resumed).await;

    assert_eq!(report.end, TurnEnd::Complete);
    assert!(resumed.is_completed());
    assert_eq!(resumed.step_count(), 4);
    assert_eq!(last_text(&fake.requests()[2]), CONTINUE_RUN);
}

#[test]
fn a_run_that_takes_the_name_of_a_finished_one_dates_from_its_own_start() {
    let (dir, store) = store();
    stored_by_3x(
        &dir,
        "nightly",
        &json!({
            "kind": "agent",
            "name": "nightly",
            "created_at": "2026-11-01T02:00:00Z",
            "updated_at": "2026-11-01T03:00:00Z",
            "agent": {"objective": "last night's job", "messages": [], "cwd": "/work",
                      "auto_approve": false, "completed": true, "summary": "done", "step_count": 2},
        }),
    );
    let fake = FakeProvider::new();
    let options = AgentOptions {
        max_steps: 5,
        auto_approve: false,
    };
    let mut agent = Agent::start("tonight's job", options, setup(&fake, &settings(), None));
    agent.engine_mut().name_session("nightly");

    agent.save(&store).unwrap();

    let file = raw(&store, "nightly");
    assert_eq!(file["agent"]["objective"], "tonight's job");
    assert_eq!(file["created_at"], "2026-12-09T12:00:00Z");
}

#[tokio::test]
async fn an_agent_session_of_3x_is_taken_up_and_its_marker_is_not_shown() {
    let (dir, store) = store();
    stored_by_3x(
        &dir,
        "ag2",
        &json!({
            "kind": "agent",
            "name": "ag2",
            "updated_at": "2026-12-09T08:19:31.502231Z",
            "agent": {
                "objective": "rename the files",
                "messages": [
                    {"role": "system", "content": "You are GPTerminal Agent, an autonomous AI agent running inside a Linux terminal."},
                    {"role": "user", "content": "rename the files"},
                    {"role": "assistant", "content": "Renaming now."},
                    {"role": "user", "content": "Continue. If all steps are complete, include [AGENT_DONE] and a summary."}
                ],
                "cwd": "/path/to/project",
                "auto_approve": false,
                "completed": false,
                "summary": "",
                "step_count": 2
            }
        }),
    );
    let fake = FakeProvider::new();
    let session = || {
        store
            .open::<Message>("ag2", SessionKind::Agent)
            .unwrap()
            .unwrap()
    };

    // 3.x went on in whatever directory the user was in, with its tools
    // working there, and kept the old path in the file.
    let elsewhere = setup(&fake, &settings(), Some(FakeToolbox::new()));
    let Err(refused) = Agent::resume(session(), 0, elsewhere) else {
        panic!("a run of another directory was taken up");
    };
    assert_eq!(
        refused.to_string(),
        "agent session \"ag2\" was started in /path/to/project and cannot be continued in \
         /work/project"
    );
    assert_eq!(
        refused.hint().unwrap(),
        "change to /path/to/project and run `gpterminal resume ag2` there"
    );

    let mut there = setup(&fake, &settings(), Some(FakeToolbox::new()));
    there.system.work_dir = "/path/to/project".to_owned();
    let mut agent = Agent::resume(session(), 0, there).unwrap();
    assert_eq!(agent.cwd(), "/path/to/project");
    assert!(agent.plan().is_empty());
    fake.reply(
        Reply::new()
            .text("Finished the work.\n[AGENT")
            .text("_DONE]\nSummary: renamed the files."),
    );

    let (report, events) = run(&mut agent).await;

    // The session ended with 3.x's own request to continue; none is added.
    let request = &fake.requests()[0];
    assert_eq!(
        roles(&request.messages),
        ["system", "user", "assistant", "user"]
    );
    assert!(last_text(request).starts_with("Continue. If all steps are complete"));
    assert!(!request.messages[0].text().contains("Linux"));

    assert!(agent.is_completed());
    assert_eq!(agent.summary(), "Summary: renamed the files.");
    assert_eq!(agent.step_count(), 3);
    assert_eq!(
        events.text(),
        "Finished the work.\n\nSummary: renamed the files."
    );
    assert_eq!(
        report.text,
        "Finished the work.\n\nSummary: renamed the files."
    );
    // The history replays what the model said, marker included.
    assert!(agent.engine().history()[4].text().contains("[AGENT_DONE]"));

    agent.save(&store).unwrap();
    let file = raw(&store, "ag2");
    assert_eq!(file["agent"]["completed"], true);
    assert_eq!(file["agent"]["cwd"], "/path/to/project");
    assert_eq!(file["agent"]["step_count"], 3);
}

#[tokio::test]
async fn text_that_only_looks_like_the_start_of_the_marker_is_shown_in_full() {
    let fake = FakeProvider::new();
    let toolbox = FakeToolbox::new();
    let options = AgentOptions {
        max_steps: 5,
        auto_approve: false,
    };
    let mut agent = Agent::start("list", options, setup(&fake, &settings(), Some(toolbox)));
    fake.reply(
        Reply::new()
            .text("See [AGENT")
            .tool_call("call_1", "read_file", "{}"),
    );
    fake.reply(Reply::new().text("Items: [A").text("] and [AG"));

    let (_, events) = run(&mut agent).await;

    assert_eq!(events.text(), "See [AGENTItems: [A] and [AG");
    let lines = events.lines();
    let held = lines.iter().position(|line| line == "text [AGENT").unwrap();
    assert_eq!(lines[held + 1], "start call_1 read_file");
    assert_eq!(lines[lines.len() - 2..], ["text [AG", "finished complete"]);
}

#[tokio::test]
async fn the_plan_phase_is_read_only_and_the_approved_plan_is_carried_out_and_saved() {
    let (_dir, store) = store();
    let fake = FakeProvider::new();
    let toolbox = FakeToolbox::new();
    let options = AgentOptions {
        max_steps: 10,
        auto_approve: false,
    };
    let mut agent = Agent::start(
        "tidy up",
        options,
        setup(&fake, &settings(), Some(toolbox.clone())),
    );
    fake.reply(Reply::new().tool_call("call_1", "read_file", "{}"));
    fake.reply(Reply::new().text("Plan:\n1. Read the code\n2. Change it"));
    fake.reply(Reply::new().text("Changed."));
    let events = Recorder::default();
    let cancel = CancellationToken::new();

    let report = agent.make_plan(&events, &cancel).await;

    assert_eq!(report.end, TurnEnd::Complete);
    let requests = fake.requests();
    assert!(last_text(&requests[0]).starts_with("Objective: tidy up\n\n"));
    assert_eq!(requests[0].tools, [tool("read_file")]);
    assert!(requests[0].messages[0].text().contains("plan mode"));
    assert_eq!(toolbox.modes(), [ApprovalMode::Plan]);
    let titles: Vec<&str> = agent
        .plan()
        .iter()
        .map(|step| step.title.as_str())
        .collect();
    assert_eq!(titles, ["Read the code", "Change it"]);
    assert!(!agent.plan_approved());
    // Planning is not carrying out: no step is counted, nothing is complete.
    assert_eq!(agent.step_count(), 0);
    assert!(!agent.is_completed());
    // The run itself is back under its own approval mode.
    assert_eq!(agent.engine().tools().len(), 3);
    assert!(!agent.engine().history()[0].text().contains("plan mode"));

    agent.approve_plan();
    let (report, _) = run(&mut agent).await;

    assert_eq!(report.end, TurnEnd::Complete);
    let execution = &fake.requests()[2];
    assert_eq!(last_text(execution), PLAN_APPROVED);
    assert_eq!(execution.tools.len(), 3);
    assert_eq!(execution.messages.len(), 6);
    assert_eq!(agent.step_count(), 1);
    assert!(agent.is_completed());

    agent.engine_mut().name_session("tidy");
    agent.save(&store).unwrap();
    let file = raw(&store, "tidy");
    assert_eq!(
        file["agent"]["plan"],
        json!([
            {"title": "Read the code", "status": "pending"},
            {"title": "Change it", "status": "pending"},
        ])
    );
    assert_eq!(file["agent"]["plan_approved"], true);
    let resumed = Agent::resume(
        store.load::<Message>("tidy").unwrap(),
        0,
        setup(&fake, &settings(), Some(toolbox)),
    )
    .unwrap();
    assert_eq!(resumed.plan().len(), 2);
    assert_eq!(resumed.plan()[1].status, PlanStatus::Pending);
    assert!(resumed.plan_approved());
}

#[tokio::test]
async fn an_approved_plan_is_announced_until_the_model_has_heard_it() {
    let (_dir, store) = store();
    let fake = FakeProvider::new();
    let toolbox = FakeToolbox::new();
    let options = AgentOptions {
        max_steps: 10,
        auto_approve: false,
    };
    let mut agent = Agent::start(
        "tidy up",
        options,
        setup(&fake, &settings(), Some(toolbox.clone())),
    );
    fake.reply(Reply::new().text("1. Read the code\n2. Change it"));
    agent
        .make_plan(&Recorder::default(), &CancellationToken::new())
        .await;
    agent.approve_plan();
    agent.engine_mut().name_session("tidy");

    // Cancelled before a call was made, then a call that fails at once:
    // neither leaves the approval in the history.
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let report = agent.run(&Recorder::default(), &cancelled).await;
    assert_eq!(report.end, TurnEnd::Cancelled);
    fake.reply(Reply::failure(unauthorized()));
    let (report, _) = run(&mut agent).await;
    assert_eq!(report.end, TurnEnd::Failed(unauthorized()));
    assert_eq!(
        roles(agent.engine().history()),
        ["system", "user", "assistant"]
    );
    agent.save(&store).unwrap();

    // The last instruction the model has is still "change nothing yet",
    // so the next run has to say that the plan is approved.
    fake.reply(
        Reply::new()
            .text("Reading.")
            .tool_call("call_1", "read_file", "{}"),
    );
    fake.reply(Reply::new().text("Changed."));
    let (report, _) = run(&mut agent).await;
    assert_eq!(report.end, TurnEnd::Complete);
    let requests = fake.requests();
    assert_eq!(last_text(&requests[2]), PLAN_APPROVED);
    // Said once: the round after it does not repeat it, nor does a later run.
    let approvals = |request: &ChatRequest| {
        request
            .messages
            .iter()
            .filter(|message| message.text() == PLAN_APPROVED)
            .count()
    };
    assert_eq!(approvals(&requests[3]), 1);
    fake.reply(Reply::new().text("Nothing more to do."));
    run(&mut agent).await;
    assert_eq!(last_text(&fake.requests()[4]), CONTINUE_RUN);
    assert_eq!(approvals(&fake.requests()[4]), 1);

    // The session saved before the model had heard it resumes the same way.
    let unheard = Agent::resume(
        store.load::<Message>("tidy").unwrap(),
        0,
        setup(&fake, &settings(), Some(toolbox.clone())),
    );
    let mut unheard = unheard.unwrap();
    fake.reply(Reply::new().text("Changed."));
    run(&mut unheard).await;
    assert_eq!(last_text(&fake.requests()[5]), PLAN_APPROVED);

    // One saved after it had does not hear it twice.
    agent.save(&store).unwrap();
    let heard = Agent::resume(
        store.load::<Message>("tidy").unwrap(),
        0,
        setup(&fake, &settings(), Some(toolbox)),
    );
    let mut heard = heard.unwrap();
    fake.reply(Reply::new().text("Still done."));
    run(&mut heard).await;
    assert_eq!(last_text(&fake.requests()[6]), CONTINUE_RUN);
    assert_eq!(approvals(&fake.requests()[6]), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn a_run_is_at_home_in_its_directory_however_the_path_is_spelled() {
    let (dir, store) = store();
    let real = tempfile::tempdir().unwrap();
    let links = tempfile::tempdir().unwrap();
    let link = links.path().join("project");
    std::os::unix::fs::symlink(real.path(), &link).unwrap();
    // 3.x recorded the directory as the shell spelled it, links included.
    stored_by_3x(
        &dir,
        "linked",
        &json!({
            "kind": "agent",
            "name": "linked",
            "agent": {
                "objective": "rename the files",
                "messages": [{"role": "user", "content": "rename the files"}],
                "cwd": link.to_string_lossy(),
                "step_count": 1
            }
        }),
    );
    let fake = FakeProvider::new();
    let mut here = setup(&fake, &settings(), None);
    here.system.work_dir = real.path().canonicalize().unwrap().display().to_string();

    let agent = Agent::resume(store.load::<Message>("linked").unwrap(), 0, here).unwrap();

    assert_eq!(
        agent.cwd(),
        real.path().canonicalize().unwrap().to_string_lossy()
    );
}

#[tokio::test]
async fn a_run_that_fails_at_once_can_be_run_again_with_its_objective() {
    let fake = FakeProvider::new();
    let options = AgentOptions {
        max_steps: 3,
        auto_approve: false,
    };
    let mut agent = Agent::start("ship it", options, setup(&fake, &settings(), None));
    fake.reply(Reply::failure(unauthorized()));
    fake.reply(Reply::new().text("Shipped."));

    let (report, _) = run(&mut agent).await;
    assert_eq!(report.end, TurnEnd::Failed(unauthorized()));
    assert!(!agent.is_completed());
    assert_eq!(roles(agent.engine().history()), ["system"]);

    let (report, _) = run(&mut agent).await;
    assert_eq!(report.end, TurnEnd::Complete);
    assert_eq!(last_text(&fake.requests()[1]), "ship it");
    assert_eq!(roles(&fake.requests()[1].messages), ["system", "user"]);
}

#[tokio::test]
async fn a_run_compacted_before_it_goes_on_is_told_to_go_on() {
    let (dir, store) = store();
    stored_by_3x(
        &dir,
        "long",
        &json!({
            "kind": "agent",
            "name": "long",
            "agent": {
                "objective": "rename the files",
                "messages": [
                    {"role": "user", "content": "rename the files"},
                    {"role": "assistant", "content": "Renaming now."},
                    {"role": "user", "content": "Continue. If all steps are complete, include [AGENT_DONE] and a summary."}
                ],
                "step_count": 1
            }
        }),
    );
    let fake = FakeProvider::new();
    let settings = settings_from("model: test-model\nauto_compact: true\n");
    let session = store.load::<Message>("long").unwrap();
    let mut agent = Agent::resume(session, 5, setup(&fake, &settings, None)).unwrap();
    // The file names no directory, so the run is at home wherever it is.
    assert_eq!(agent.cwd(), "/work/project");
    // The first call reports a nearly full window and then breaks off
    // without a word, so the session still ends with 3.x's own request.
    fake.reply(
        Reply::new()
            .usage(Usage {
                input: 90_000,
                ..Usage::default()
            })
            .fails_with(AiError::network("reset")),
    );
    fake.reply(Reply::new().text("Two of five files are renamed."));
    fake.reply(Reply::new().text("All five are renamed."));

    let (first, _) = run(&mut agent).await;
    assert_eq!(first.end, TurnEnd::Failed(AiError::network("reset")));
    let (second, events) = run(&mut agent).await;

    assert_eq!(second.end, TurnEnd::Complete);
    assert_eq!(
        events.lines()[..2],
        [
            "notice the context window is nearly full: summarising the conversation",
            "notice conversation compacted: 3 messages summarised",
        ]
    );
    // No message of the user follows the summary, so the history says
    // itself that the work goes on: a request cannot end with the summary.
    let request = &fake.requests()[2];
    assert_eq!(
        roles(&request.messages),
        ["system", "user", "assistant", "user"]
    );
    assert_eq!(
        last_text(request),
        "Continue the task from where your summary leaves off."
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn turns_can_run_on_another_task_than_the_one_that_renders() {
    let fake = FakeProvider::new();
    let toolbox = FakeToolbox::new();
    let mut engine = engine(Mode::Chat, &fake, &toolbox);
    let options = AgentOptions {
        max_steps: 2,
        auto_approve: false,
    };
    let mut agent = Agent::start("say hello", options, setup(&fake, &settings(), None));
    fake.reply(Reply::new().text("Hello."));
    fake.reply(Reply::new().text("Hello again."));

    // A front end keeps drawing while the turn runs elsewhere and gets the
    // events through a channel.
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let turn = tokio::spawn(async move {
        let forward = move |event: Event| {
            let _ = sender.send(event);
        };
        let cancel = CancellationToken::new();
        let chat = engine.send("hi", &forward, &cancel).await;
        let run = agent.run(&forward, &cancel).await;
        (chat, run)
    });

    let mut texts = Vec::new();
    while let Some(event) = receiver.recv().await {
        if let Event::Text { delta } = event {
            texts.push(delta);
        }
    }
    let (chat, run) = turn.await.unwrap();
    assert_eq!(texts, ["Hello.", "Hello again."]);
    assert_eq!(chat.end, TurnEnd::Complete);
    assert_eq!(run.end, TurnEnd::Complete);
}

/// One chunk of a chat completions stream.
fn chunk(delta: Value, finish_reason: Value) -> String {
    let chunk = json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}]});
    format!("data: {chunk}\n\n")
}

#[tokio::test]
async fn a_turn_with_a_tool_round_runs_against_a_server_speaking_chat_completions() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let asks_for_a_tool = [
        chunk(
            json!({"role": "assistant", "content": "Let me look."}),
            Value::Null,
        ),
        chunk(
            json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function",
                "function": {"name": "read_file", "arguments": "{\"path\":"}}]}),
            Value::Null,
        ),
        chunk(
            json!({"tool_calls": [{"index": 0, "function": {"arguments": "\"a.txt\"}"}}]}),
            Value::Null,
        ),
        chunk(json!({}), json!("tool_calls")),
        "data: [DONE]\n\n".to_owned(),
    ]
    .concat();
    let answers = [
        chunk(json!({"content": "It holds "}), Value::Null),
        chunk(json!({"content": "two lines."}), json!("stop")),
        "data: [DONE]\n\n".to_owned(),
    ]
    .concat();
    for body in [asks_for_a_tool, answers] {
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
    }
    let settings = settings_from(&format!(
        "model: local-model\napi_base_url: {}/v1\napi_key: test-key\n",
        server.uri()
    ));
    let client = gpterminal_ai::connect(
        &settings,
        gpterminal_core::http::client_without_proxy().unwrap(),
        gpterminal_core::Redactor::new(),
        Arc::new(gpterminal_core::NoUsage),
    )
    .unwrap();
    let toolbox = FakeToolbox::new();
    let mut engine = Engine::new(
        Mode::Code,
        Setup {
            client,
            ..setup(&FakeProvider::new(), &settings, Some(toolbox.clone()))
        },
    );

    let (report, events) = send(&mut engine, "what is in a.txt?").await;

    assert_eq!(report.end, TurnEnd::Complete);
    assert_eq!(report.text, "It holds two lines.");
    assert_eq!(report.rounds, 2);
    assert_eq!(toolbox.ran(), ["read_file"]);
    assert_eq!(
        events.lines(),
        [
            "text Let me look.",
            "start call_1 read_file",
            "output call_1 working",
            "finish call_1 Ok",
            "text It holds ",
            "text two lines.",
            "finished complete",
        ]
    );
    assert_eq!(
        engine.history()[2].tool_calls[0].arguments,
        "{\"path\":\"a.txt\"}"
    );

    // The second request carried the call and its result back, with the
    // same tools and the same system prompt as the first.
    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 2);
    let first: Value = serde_json::from_slice(&received[0].body).unwrap();
    let second: Value = serde_json::from_slice(&received[1].body).unwrap();
    assert_eq!(second["model"], "local-model");
    assert_eq!(second["tools"], first["tools"]);
    assert_eq!(second["tools"].as_array().unwrap().len(), 3);
    assert_eq!(second["messages"][0], first["messages"][0]);
    assert_eq!(second["messages"][2]["tool_calls"][0]["id"], "call_1");
    assert_eq!(second["messages"][3]["role"], "tool");
    assert_eq!(second["messages"][3]["tool_call_id"], "call_1");
    assert_eq!(second["messages"][3]["content"], "ran read_file");
}
