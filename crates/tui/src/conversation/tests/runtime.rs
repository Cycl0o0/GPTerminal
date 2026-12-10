//! Whole conversations: the real engine and tool layer on a scripted model,
//! driven by keys as the terminal would send them.

use crossterm::event::KeyCode;
use gpterminal_agent::engine::Mode;
use gpterminal_ai::fake::Reply;
use gpterminal_ai::{ApiError, Message, MessageRole, Usage};
use gpterminal_core::Session;
use gpterminal_core::session::SessionData;
use gpterminal_core::settings::{ApprovalMode, Effort, ProviderKind};
use serde_json::json;

use super::support::{Fixture, Options, ctrl, fixture, key, typed};
use crate::conversation::runtime::{Incoming, Report};
use crate::slash::history;

fn roles(fixture: &Fixture) -> Vec<&'static str> {
    fixture
        .app
        .engine
        .as_ref()
        .expect("the engine is back")
        .history()
        .iter()
        .map(|message| message.role.as_str())
        .collect()
}

fn write_call(path: &str, content: &str) -> Reply {
    Reply::new().text("I'll write it.").tool_call(
        "call_1",
        "write_file",
        json!({"path": path, "content": content}).to_string(),
    )
}

fn saved(fixture: &Fixture, name: &str) -> Session<Message> {
    fixture.sessions().load(name).unwrap()
}

/// An entry as one line, whatever rows the screen's width broke it into.
fn unwrapped(entry: &str) -> String {
    entry
        .split(" / ")
        .flat_map(str::split_whitespace)
        .collect::<Vec<_>>()
        .join(" ")
}

fn conversation_of(
    fixture: &Fixture,
    name: &str,
) -> gpterminal_core::session::Conversation<Message> {
    let SessionData::Code(conversation) = saved(fixture, name).data else {
        panic!("a code conversation is saved as one");
    };
    conversation
}

#[tokio::test]
async fn a_turn_is_streamed_shown_and_kept_in_the_named_session() {
    let mut fixture = fixture(Options {
        session: Some("notes"),
        ..Options::default()
    });
    fixture.fake.reply(
        Reply::new()
            .reasoning("Simple.")
            .text("Hello ")
            .text("there.")
            .usage(Usage {
                input: 1_200,
                output: 30,
                ..Usage::default()
            }),
    );

    fixture.enter("hi");
    fixture.until_idle().await;

    assert_eq!(
        fixture.entries(),
        ["user: hi", "thought: Simple.", "answer: Hello there."]
    );
    assert_eq!(roles(&fixture), ["system", "user", "assistant"]);
    assert_eq!(fixture.app.state.facts.totals.usage.input, 1_200);
    assert_eq!(fixture.app.state.facts.session.as_deref(), Some("notes"));
    let session = saved(&fixture, "notes");
    let SessionData::Code(conversation) = session.data else {
        panic!("a code conversation is saved as one");
    };
    assert_eq!(conversation.transcript.len(), 2);
    assert_eq!(conversation.transcript[1].content, "Hello there.");
    assert_eq!(fixture.app.saved_as.as_deref(), Some("notes"));
}

#[tokio::test]
async fn an_unnamed_conversation_writes_no_session_and_comes_back_whole() {
    let mut fixture = fixture(Options::default());
    fixture.fake.reply(Reply::new().text("Hello."));
    fixture.enter("hi");
    fixture.until_idle().await;
    fixture.enter("exit");
    assert!(fixture.app.has_left());

    let sessions = fixture.sessions();
    let ending = fixture.app.finish(false).await.unwrap();

    assert_eq!(ending.saved_as, None);
    assert!(ending.unsaved.is_none());
    assert!(!ending.stopped_by_signal);
    assert_eq!(ending.engine.transcript().len(), 2);
    assert!(sessions.list().unwrap().entries.is_empty());
}

#[tokio::test]
async fn a_file_is_written_only_after_yes_on_its_card() {
    let mut fixture = fixture(Options::default());
    fixture.fake.reply(write_call("notes/a.txt", "one\ntwo\n"));
    fixture.fake.reply(Reply::new().text("Written."));
    let target = fixture.work_dir.join("notes/a.txt");

    fixture.enter("write it");
    fixture.until_asked().await;

    assert!(
        !target.exists(),
        "nothing is written while the card is open"
    );
    let rows = super::support::body(&fixture.app.state).join("\n");
    assert!(rows.contains("notes/a.txt"), "{rows}");
    assert!(rows.contains("new file"), "{rows}");
    assert!(rows.contains("+one") || rows.contains("+ one"), "{rows}");

    fixture.answer('y');
    fixture.until_idle().await;

    assert_eq!(std::fs::read_to_string(&target).unwrap(), "one\ntwo\n");
    assert_eq!(
        fixture.entries(),
        [
            "user: write it",
            "answer: I'll write it.",
            "tool write_file: Ok",
            "answer: Written."
        ]
    );
    assert_eq!(
        roles(&fixture),
        ["system", "user", "assistant", "tool", "assistant"]
    );
}

#[tokio::test]
async fn no_on_the_card_leaves_the_file_alone_and_tells_the_model() {
    let mut fixture = fixture(Options::default());
    fixture.fake.reply(write_call("a.txt", "x"));
    fixture.fake.reply(Reply::new().text("Then I won't."));

    fixture.enter("write it");
    fixture.until_asked().await;
    fixture.answer('n');
    fixture.until_idle().await;

    assert!(!fixture.work_dir.join("a.txt").exists());
    assert_eq!(fixture.entries()[2], "tool write_file: Denied");
    let requests = fixture.fake.requests();
    let told = requests[1].messages.last().unwrap();
    assert_eq!(told.role, MessageRole::Tool);
    assert!(told.is_error);
}

#[tokio::test]
async fn always_on_a_write_stops_the_asking_for_the_session() {
    let mut fixture = fixture(Options::default());
    fixture.fake.reply(write_call("a.txt", "first"));
    fixture.fake.reply(Reply::new().tool_call(
        "call_2",
        "write_file",
        json!({"path": "b.txt", "content": "second"}).to_string(),
    ));
    fixture.fake.reply(Reply::new().text("Both written."));

    fixture.enter("write two files");
    fixture.until_asked().await;
    fixture.answer('a');
    fixture.until_idle().await;

    assert_eq!(
        std::fs::read_to_string(fixture.work_dir.join("b.txt")).unwrap(),
        "second"
    );
    assert!(fixture.app.state.card().is_none());
}

// The scripted command is a line for a POSIX shell.
#[cfg(unix)]
#[tokio::test]
async fn a_command_runs_after_yes_and_its_output_reaches_the_transcript() {
    let mut fixture = fixture(Options::default());
    fixture.fake.reply(Reply::new().tool_call(
        "call_1",
        "run_command",
        json!({"command": "echo made > made.txt && cat made.txt"}).to_string(),
    ));
    fixture.fake.reply(Reply::new().text("Done."));

    fixture.enter("make it");
    fixture.until_asked().await;
    assert!(!fixture.work_dir.join("made.txt").exists());
    fixture.answer('y');
    fixture.until_idle().await;

    assert!(fixture.work_dir.join("made.txt").exists());
    fixture.app.dispatch(ctrl('o'));
    let rows = super::support::body(&fixture.app.state).join("\n");
    assert!(rows.contains("exit 0"), "{rows}");
    assert!(rows.contains("│ made"), "{rows}");
}

// The policy reads `ls` as an inspection only for a POSIX shell.
#[cfg(unix)]
#[tokio::test]
async fn a_read_only_command_runs_without_a_card() {
    let mut fixture = fixture(Options::default());
    fixture.fake.reply(Reply::new().tool_call(
        "call_1",
        "run_command",
        json!({"command": "ls"}).to_string(),
    ));
    fixture.fake.reply(Reply::new().text("Listed."));

    fixture.enter("list");
    fixture.until_idle().await;

    assert_eq!(fixture.entries()[1], "tool run_command: Ok");
    assert!(fixture.app.state.card().is_none());
}

#[tokio::test]
async fn cancelling_keeps_the_partial_answer_and_a_history_that_can_go_on() {
    let mut fixture = fixture(Options {
        session: Some("cut"),
        ..Options::default()
    });
    fixture.fake.reply(Reply::new().text("Half an ans").hangs());
    fixture.fake.reply(Reply::new().text("Here I am again."));

    fixture.enter("hello");
    fixture
        .until("the answer has begun", |app| {
            super::support::entries(&app.state).len() == 2
        })
        .await;
    fixture.app.dispatch(key(KeyCode::Esc));
    fixture.until_idle().await;

    assert_eq!(
        fixture.entries(),
        [
            "user: hello",
            "answer: Half an ans",
            "status: · cancelled; what had arrived is kept"
        ]
    );
    assert_eq!(fixture.fake.cancellations(), 1);
    assert_eq!(roles(&fixture), ["system", "user", "assistant"]);
    // What arrived is saved too.
    let SessionData::Code(conversation) = saved(&fixture, "cut").data else {
        panic!("a code conversation is saved as one");
    };
    assert_eq!(conversation.transcript[1].content, "Half an ans");

    fixture.enter("still there?");
    fixture.until_idle().await;
    assert_eq!(
        fixture.entries().last().unwrap(),
        "answer: Here I am again."
    );
}

#[tokio::test]
async fn ctrl_c_on_a_card_stops_the_turn_and_nothing_is_written() {
    let mut fixture = fixture(Options::default());
    fixture.fake.reply(write_call("a.txt", "x"));

    fixture.enter("write it");
    fixture.until_asked().await;
    fixture.app.dispatch_at(
        ctrl('c'),
        std::time::Instant::now() + std::time::Duration::from_secs(2),
    );
    fixture.until_idle().await;

    assert!(!fixture.work_dir.join("a.txt").exists());
    assert!(fixture.app.state.card().is_none());
    assert_eq!(
        fixture.fake.requests().len(),
        1,
        "the model is not asked again"
    );
    // Every call kept in the history has its result.
    assert_eq!(roles(&fixture), ["system", "user", "assistant", "tool"]);
}

#[tokio::test]
async fn leaving_while_a_card_waits_takes_the_card_down_and_stops_the_turn() {
    let mut fixture = fixture(Options::default());
    fixture.fake.reply(write_call("a.txt", "x"));

    fixture.enter("write it");
    fixture.until_asked().await;
    // What a closed terminal or a signal does: no key answers the card.
    fixture.app.leave();
    fixture
        .until("the turn has stopped", |app| app.has_left())
        .await;

    assert!(fixture.app.state.card().is_none());
    assert!(!fixture.work_dir.join("a.txt").exists());
    let ending = fixture.app.finish(false).await.unwrap();
    assert_eq!(ending.engine.history().len(), 4);
}

#[tokio::test]
async fn a_failed_turn_can_be_sent_again() {
    let mut fixture = fixture(Options::default());
    fixture.fake.reply(Reply::failure(
        ApiError::new(ProviderKind::OpenAi, 401, "bad key").into(),
    ));
    fixture.fake.reply(Reply::new().text("Now it works."));

    fixture.enter("hello");
    fixture.until_idle().await;

    let shown = fixture.entries();
    assert_eq!(shown.len(), 2);
    assert!(shown[1].starts_with("failure: Error: "), "{shown:?}");
    assert_eq!(
        roles(&fixture),
        ["system"],
        "the message was taken back out"
    );

    fixture.app.dispatch(key(KeyCode::Up));
    assert_eq!(fixture.app.state.editor.text(), "hello");
    fixture.app.dispatch(key(KeyCode::Enter));
    fixture.until_idle().await;
    assert_eq!(fixture.entries().last().unwrap(), "answer: Now it works.");
}

#[tokio::test]
async fn ctrl_n_replaces_the_conversation_only_after_yes() {
    let mut fixture = fixture(Options {
        session: Some("work"),
        ..Options::default()
    });
    fixture.fake.reply(Reply::new().text("Hello."));
    fixture.enter("hi");
    fixture.until_idle().await;

    fixture.app.dispatch(ctrl('n'));
    let rows = super::support::body(&fixture.app.state).join("\n");
    assert!(rows.contains("saved session work"), "{rows}");
    fixture.app.dispatch(typed('n'));
    assert_eq!(fixture.entries().len(), 2);

    fixture.app.dispatch(ctrl('n'));
    fixture.app.dispatch(typed('y'));

    assert_eq!(fixture.entries(), ["status: · new conversation"]);
    assert_eq!(roles(&fixture), ["system"]);
    // The card said so: the new conversation takes the place of the old
    // one in the session, at once as in 3.x.
    assert!(conversation_of(&fixture, "work").transcript.is_empty());
}

#[tokio::test]
async fn clear_asks_first_and_a_declined_one_leaves_the_saved_session_alone() {
    let mut fixture = fixture(Options {
        session: Some("work"),
        ..Options::default()
    });
    fixture.fake.reply(Reply::new().text("Hello."));
    fixture.enter("hi");
    fixture.until_idle().await;
    assert_eq!(conversation_of(&fixture, "work").transcript.len(), 2);

    fixture.enter("/clear");
    let rows = super::support::body(&fixture.app.state).join("\n");
    assert!(rows.contains("in the saved session work"), "{rows}");
    fixture.app.dispatch(typed('n'));
    fixture.enter("/quit");
    let sessions = fixture.sessions();
    let ending = fixture.app.finish(false).await.unwrap();

    assert_eq!(ending.engine.transcript().len(), 2);
    let session: Session<Message> = sessions.load("work").unwrap();
    let SessionData::Code(conversation) = session.data else {
        panic!("a code conversation is saved as one");
    };
    assert_eq!(conversation.transcript.len(), 2);
    assert_eq!(conversation.history.len(), 3);
}

#[tokio::test]
async fn an_unnamed_chat_is_kept_after_every_turn_and_when_it_is_started_afresh() {
    let mut fixture = fixture(Options {
        mode: Mode::Chat,
        keeps_unnamed: true,
        ..Options::default()
    });
    fixture.fake.reply(Reply::new().text("Hello."));
    fixture.fake.reply(Reply::new().text("So far so ").hangs());

    fixture.enter("hi");
    fixture.until_idle().await;
    assert_eq!(*fixture.kept.lock().unwrap(), [["hi", "Hello."]]);

    // A turn that was cancelled is kept with what had arrived, as on
    // Ctrl+X in 3.x.
    fixture.enter("and then?");
    fixture
        .until("the answer has begun", |app| {
            super::support::entries(&app.state).len() == 4
        })
        .await;
    fixture.app.dispatch(key(KeyCode::Esc));
    fixture.until_idle().await;
    assert_eq!(fixture.kept.lock().unwrap().len(), 2);
    assert_eq!(fixture.kept.lock().unwrap()[1][3], "So far so");

    fixture.app.dispatch(ctrl('n'));
    fixture.app.dispatch(typed('y'));
    assert_eq!(fixture.kept.lock().unwrap().len(), 3);
    assert!(fixture.kept.lock().unwrap()[2].is_empty());

    // Nothing changed since: leaving writes nothing more, and no session
    // was made of a conversation without a name.
    fixture.enter("/quit");
    let kept = std::sync::Arc::clone(&fixture.kept);
    let sessions = fixture.sessions();
    let ending = fixture.app.finish(false).await.unwrap();
    assert_eq!(kept.lock().unwrap().len(), 3);
    assert!(ending.unsaved.is_none());
    assert_eq!(ending.saved_as, None);
    assert!(sessions.list().unwrap().entries.is_empty());
}

#[tokio::test]
async fn what_changed_without_a_turn_is_kept_when_the_ui_ends() {
    let mut fixture = fixture(Options {
        mode: Mode::Chat,
        keeps_unnamed: true,
        ..Options::default()
    });
    std::fs::write(fixture.work_dir.join("a.txt"), "alpha\n").unwrap();
    fixture.enter("/add a.txt");
    fixture
        .until("the file has been added", |app| {
            !super::support::entries(&app.state).is_empty()
        })
        .await;
    assert!(fixture.kept.lock().unwrap().is_empty());

    // What `run` does on every way out, a failed terminal included.
    let kept = std::sync::Arc::clone(&fixture.kept);
    fixture.app.finish(false).await.unwrap();

    assert_eq!(*kept.lock().unwrap(), [["[added file a.txt]"]]);
}

#[tokio::test]
async fn ctrl_n_during_a_turn_stops_the_turn_first() {
    let mut fixture = fixture(Options::default());
    fixture
        .fake
        .reply(Reply::new().text("An answer that ").hangs());
    fixture.fake.reply(Reply::new().text("Fresh."));

    fixture.enter("hello");
    fixture
        .until("the answer has begun", |app| {
            super::support::entries(&app.state).len() == 2
        })
        .await;
    fixture.app.dispatch(ctrl('n'));
    fixture.app.dispatch(typed('y'));
    fixture.until_idle().await;

    assert_eq!(fixture.entries(), ["status: · new conversation"]);
    assert_eq!(roles(&fixture), ["system"]);

    fixture.enter("a new start");
    fixture.until_idle().await;
    let requests = fixture.fake.requests();
    let sent: Vec<&str> = requests[1]
        .messages
        .iter()
        .map(|message| message.role.as_str())
        .collect();
    assert_eq!(sent, ["system", "user"], "nothing of the old turn is sent");
}

#[tokio::test]
async fn model_effort_and_approval_change_the_session_and_say_how_to_keep_it() {
    let mut fixture = fixture(Options {
        explains: true,
        ..Options::default()
    });
    let _ = fixture
        .fake
        .clone()
        .with_models(["test-model", "other-model"]);

    fixture.enter("/effort high");
    fixture.enter("/approval yolo");
    fixture.enter("/model other-model");
    assert_eq!(
        fixture.app.state.flash.as_ref().unwrap().text,
        "checking other-model against the provider's models"
    );
    fixture
        .until("the model has been checked", |app| {
            super::support::entries(&app.state).len() == 6
        })
        .await;

    let engine = fixture.app.engine.as_ref().unwrap();
    assert_eq!(engine.settings().effort(), Effort::High);
    assert_eq!(engine.settings().approval_mode(), ApprovalMode::Yolo);
    assert_eq!(engine.settings().model(), "other-model");
    let facts = &fixture.app.state.facts;
    assert_eq!(
        (facts.effort, facts.approval, facts.model.as_str()),
        (Effort::High, ApprovalMode::Yolo, "other-model")
    );
    let shown = fixture.entries();
    assert_eq!(shown[0], "status: ✓ effort set to high for this session");
    assert_eq!(
        shown[1],
        "status: · `gpterminal config set effort high` makes it the default"
    );
    assert!(shown[2].starts_with(
        "status: ✓ approval mode set to yolo for this session: nothing is asked about"
    ));
    assert_eq!(
        shown[4],
        "status: ✓ model set to other-model for this session"
    );

    assert_eq!(
        shown[5],
        "status: · `gpterminal config set model other-model` makes it the default"
    );

    fixture.enter("/approval");
    assert!(
        fixture
            .entries()
            .last()
            .unwrap()
            .starts_with("status: · approval mode yolo: ")
    );
}

#[tokio::test]
async fn a_model_the_provider_does_not_have_is_refused_with_what_it_has() {
    let mut fixture = fixture(Options {
        explains: true,
        ..Options::default()
    });
    let _ = fixture
        .fake
        .clone()
        .with_models(["test-model", "test-model-mini", "other-model"]);

    fixture.enter("/model definitely-not-a-model");
    fixture
        .until("the model has been checked", |app| {
            !super::support::entries(&app.state).is_empty()
        })
        .await;
    fixture.enter("/model test-model-mino");
    fixture
        .until("the model has been checked", |app| {
            super::support::entries(&app.state).len() == 2
        })
        .await;

    let shown = fixture.entries();
    assert_eq!(
        unwrapped(&shown[0]),
        "failure: Error: the provider has no model named definitely-not-a-model hint: the \
         provider has: test-model, test-model-mini, other-model"
    );
    assert!(
        unwrapped(&shown[1]).contains("hint: did you mean test-model-mini? the provider has: "),
        "{}",
        shown[1]
    );
    let engine = fixture.app.engine.as_ref().unwrap();
    assert_eq!(engine.settings().model(), "test-model");
    assert_eq!(fixture.app.state.facts.model, "test-model");
}

#[tokio::test]
async fn a_model_that_could_not_be_checked_is_set_and_said_to_be_unchecked() {
    // The provider cannot say what it has.
    let mut fixture = fixture(Options {
        explains: true,
        ..Options::default()
    });
    let _ = fixture
        .fake
        .clone()
        .with_models_error(ApiError::new(ProviderKind::OpenAi, 404, "no such route").into());
    fixture.enter("/model local-model");
    fixture
        .until("the model has been checked", |app| {
            !super::support::entries(&app.state).is_empty()
        })
        .await;
    let shown = fixture.entries();
    assert!(
        unwrapped(&shown[0]).starts_with(
            "status: ! model set to local-model for this session, unchecked: the provider's \
             models could not be listed: "
        ),
        "{}",
        shown[0]
    );
    assert_eq!(
        fixture.app.engine.as_ref().unwrap().settings().model(),
        "local-model"
    );

    // The UI was given nothing to ask the provider with.
    let mut fixture = super::support::fixture(Options::default());
    fixture.enter("/model other-model");
    assert_eq!(
        unwrapped(&fixture.entries()[0]),
        "status: ! model set to other-model for this session, unchecked: this conversation \
         cannot list the provider's models"
    );
    assert_eq!(fixture.app.state.facts.model, "other-model");
}

#[tokio::test]
async fn a_value_a_command_does_not_take_changes_nothing_and_lists_what_it_takes() {
    let mut fixture = fixture(Options::default());

    fixture.enter("/approval bogus");
    fixture.enter("/frobnicate");

    let engine = fixture.app.engine.as_ref().unwrap();
    assert_eq!(engine.settings().approval_mode(), ApprovalMode::Default);
    let shown = fixture.entries();
    assert!(shown[0].contains("`/approval` takes one of: plan, default, auto-edit, yolo"));
    assert!(shown[1].contains("unknown command `/frobnicate`"));
    assert!(fixture.fake.requests().is_empty());
}

#[tokio::test]
async fn help_lists_every_command_with_its_aliases_and_the_keys() {
    let mut fixture = fixture(Options::default());
    fixture.enter("/help");
    let shown = fixture.entries();
    for needle in [
        "/model [id]",
        "/add <path>",
        "/undo",
        "/compact",
        "/quit, /exit, /q",
        "/help, /h",
    ] {
        assert!(shown[0].contains(needle), "{needle} in {}", shown[0]);
    }
    assert!(shown[1].contains("ctrl+o"));
    assert!(shown[1].contains("alt+enter, ctrl+j"));
}

#[tokio::test]
async fn tokens_shows_what_the_session_used() {
    let mut fixture = fixture(Options::default());
    fixture.fake.reply(Reply::new().text("Hello.").usage(Usage {
        input: 2_400,
        cached_input: 400,
        output: 120,
        ..Usage::default()
    }));
    fixture.enter("hi");
    fixture.until_idle().await;

    fixture.enter("/tokens");

    let shown = fixture.entries();
    let list = shown.last().unwrap();
    assert!(list.contains("test-model"), "{list}");
    assert!(list.contains("120 tokens"), "{list}");
    assert!(list.contains("of 100k tokens"), "{list}");
    assert!(list.contains("1 model call"), "{list}");
}

#[tokio::test]
async fn add_puts_a_workspace_file_before_the_model_and_refuses_one_outside() {
    let mut fixture = fixture(Options::default());
    std::fs::create_dir_all(fixture.work_dir.join("src")).unwrap();
    std::fs::write(fixture.work_dir.join("src/a.txt"), "alpha\nbeta\n").unwrap();
    std::fs::write(fixture.work_dir.join("../secret.txt"), "hidden").unwrap();

    fixture.enter("/add src/a.txt");
    fixture.enter("/add ../secret.txt");
    fixture
        .until("both files have been looked at", |app| {
            super::support::entries(&app.state).len() == 2
        })
        .await;

    let shown = fixture.entries();
    // The path is written as the system writes paths.
    let added = std::path::Path::new("src").join("a.txt");
    let added = added.display();
    assert_eq!(
        shown[0],
        format!("status: ✓ added {added} to the conversation (2 lines)")
    );
    assert!(shown[1].starts_with("failure: Error: "), "{}", shown[1]);
    let engine = fixture.app.engine.as_ref().unwrap();
    assert_eq!(engine.history().len(), 2);
    assert_eq!(
        engine.history()[1].text(),
        format!("Here are the full contents of {added} for reference:\n\n```\nalpha\nbeta\n\n```")
    );
    assert_eq!(
        engine.transcript()[0].content,
        format!("[added file {added}]")
    );
}

#[tokio::test]
async fn undo_puts_back_what_the_last_turn_wrote() {
    let mut fixture = fixture(Options {
        config: "approval_mode: yolo\n",
        ..Options::default()
    });
    let target = fixture.work_dir.join("a.txt");
    std::fs::write(&target, "before").unwrap();
    fixture.fake.reply(write_call("a.txt", "after"));
    fixture.fake.reply(Reply::new().text("Changed."));
    fixture.enter("change it");
    fixture.until_idle().await;
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "after");

    fixture.enter("/undo");

    assert_eq!(std::fs::read_to_string(&target).unwrap(), "before");
    let shown = fixture.entries();
    assert!(
        shown
            .last()
            .unwrap()
            .starts_with("status: ✓ put back 1 file: "),
        "{shown:?}"
    );
    fixture.enter("/undo");
    assert_eq!(
        fixture.entries().last().unwrap(),
        "status: · nothing to undo: the assistant has written no file"
    );
}

#[tokio::test]
async fn undo_leaves_a_file_edited_since_the_assistant_wrote_it() {
    let mut fixture = fixture(Options {
        config: "approval_mode: yolo\n",
        ..Options::default()
    });
    let notes = fixture.work_dir.join("notes.txt");
    fixture
        .fake
        .reply(write_call("notes.txt", "from the assistant\n"));
    fixture.fake.reply(Reply::new().text("Written."));
    fixture.enter("take notes");
    fixture.until_idle().await;
    std::fs::write(&notes, "from the assistant\nand by hand\n").unwrap();

    fixture.enter("/undo");

    assert_eq!(
        std::fs::read_to_string(&notes).unwrap(),
        "from the assistant\nand by hand\n"
    );
    assert_eq!(
        unwrapped(fixture.entries().last().unwrap()),
        format!(
            "status: ! nothing was undone: {} changed after the assistant wrote it, and was \
             left as it is",
            notes.display()
        )
    );
}

#[tokio::test]
async fn clear_empties_the_conversation_and_the_screen() {
    let mut fixture = fixture(Options::default());
    fixture.fake.reply(Reply::new().text("Hello."));
    fixture.enter("hi");
    fixture.until_idle().await;

    fixture.enter("/clear");
    assert_eq!(fixture.entries().len(), 2, "asked about first");
    fixture.app.dispatch(typed('y'));

    assert_eq!(fixture.entries(), ["status: · new conversation"]);
    assert_eq!(roles(&fixture), ["system"]);
    assert!(fixture.app.engine.as_ref().unwrap().transcript().is_empty());

    // With nothing in it there is nothing to ask about: the screen is
    // cleared of what commands printed.
    fixture.enter("/mcp");
    fixture.enter("/clear");
    assert_eq!(fixture.entries(), ["status: · conversation cleared"]);
}

#[tokio::test]
async fn save_names_the_session_and_never_takes_another_ones_name() {
    let mut fixture = fixture(Options {
        mode: Mode::Chat,
        ..Options::default()
    });
    fixture.fake.reply(Reply::new().text("Hello."));
    fixture.enter("hi");
    fixture.until_idle().await;

    fixture.app.dispatch(ctrl('s'));
    assert_eq!(
        fixture.entries().last().unwrap(),
        "status: ✓ saved session chat-20261209-120000"
    );
    assert_eq!(
        fixture.app.state.facts.session.as_deref(),
        Some("chat-20261209-120000")
    );
    let SessionData::Chat(_) = saved(&fixture, "chat-20261209-120000").data else {
        panic!("a chat is saved as one");
    };

    fixture.enter("/save my notes");
    assert_eq!(
        fixture.entries().last().unwrap(),
        "status: ✓ saved session my_notes"
    );
    assert_eq!(fixture.app.saved_as.as_deref(), Some("my_notes"));

    // The dated session is another conversation now; its name is taken.
    fixture.enter("/save chat-20261209-120000");
    let refused = fixture.entries().last().unwrap().clone();
    assert!(
        refused.contains("a session named chat-20261209-120000 exists already"),
        "{refused}"
    );
    assert_eq!(
        fixture.app.engine.as_ref().unwrap().session_name(),
        Some("my_notes")
    );
}

#[tokio::test]
async fn a_command_that_needs_the_conversation_waits_for_the_turn() {
    let mut fixture = fixture(Options::default());
    fixture
        .fake
        .reply(Reply::new().text("Thinking about ").hangs());

    fixture.enter("hello");
    fixture
        .until("the answer has begun", |app| {
            super::support::entries(&app.state).len() == 2
        })
        .await;
    fixture.enter("/clear");

    assert_eq!(
        fixture.entries().last().unwrap(),
        "status: ! `/clear` has to wait for the running turn: esc cancels it"
    );
    assert!(fixture.app.state.busy.is_some());
    fixture.app.dispatch(key(KeyCode::Esc));
    fixture.until_idle().await;
}

#[tokio::test]
async fn compact_replaces_the_history_by_the_models_summary() {
    let mut fixture = fixture(Options {
        session: Some("long"),
        ..Options::default()
    });
    fixture.fake.reply(Reply::new().text("Hello."));
    fixture.fake.reply(Reply::new().text("Again."));
    fixture
        .fake
        .reply(Reply::new().text("The user greeted the assistant twice."));
    fixture.enter("hi");
    fixture.until_idle().await;
    fixture.enter("hi again");
    fixture.until_idle().await;

    fixture.enter("/compact");
    assert_eq!(
        super::support::body(&fixture.app.state)
            .last()
            .unwrap()
            .trim()
            .trim_start_matches(|spinner: char| !spinner.is_ascii_alphabetic()),
        "compacting the conversation…"
    );
    fixture.until_idle().await;

    let shown = fixture.entries();
    assert!(
        shown
            .last()
            .unwrap()
            .starts_with("status: ✓ conversation compacted: "),
        "{shown:?}"
    );
    let history = fixture.app.engine.as_ref().unwrap().history();
    assert!(history.len() < 5, "the four messages gave way to a summary");
    assert!(
        history
            .iter()
            .any(|message| message.text().contains("greeted the assistant twice"))
    );
    // What was shown stays on screen, and the session file has the result.
    assert_eq!(shown[0], "user: hi");
    let SessionData::Code(conversation) = saved(&fixture, "long").data else {
        panic!("a code conversation is saved as one");
    };
    assert_eq!(conversation.history.len(), history.len());
}

#[tokio::test]
async fn a_compaction_that_is_cancelled_or_has_nothing_to_do_changes_nothing() {
    let mut fixture = fixture(Options::default());
    fixture.enter("/compact");
    fixture.until_idle().await;
    let refused = fixture.entries();
    assert!(refused[0].starts_with("failure: Error: "), "{refused:?}");

    fixture.fake.reply(Reply::new().text("Hello."));
    fixture.fake.reply(Reply::new().text("Again."));
    fixture.fake.reply(Reply::new().text("A summ").hangs());
    fixture.enter("hi");
    fixture.until_idle().await;
    fixture.enter("hi again");
    fixture.until_idle().await;
    let before = roles(&fixture);

    fixture.enter("/compact");
    fixture.app.dispatch(key(KeyCode::Esc));
    fixture.until_idle().await;

    assert_eq!(
        fixture.entries().last().unwrap(),
        "status: · cancelled; the conversation is as it was"
    );
    assert_eq!(roles(&fixture), before);
}

/// Runs git in `dir` with an identity of its own, whatever the machine's
/// configuration says.
async fn git_in(dir: &std::path::Path, arguments: &[&str]) {
    let output = gpterminal_exec::Program::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=trunk",
        ])
        .args(arguments)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", dir.join("no-such-gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .await
        .unwrap();
    assert!(
        output.success(),
        "git {arguments:?}: {}",
        output.stderr_text()
    );
}

#[tokio::test]
async fn diff_status_and_the_header_read_the_projects_repository() {
    let mut fixture = fixture(Options::default());
    let project = fixture.work_dir.clone();
    std::fs::write(project.join("a.txt"), "one\ntwo\n").unwrap();
    git_in(&project, &["init", "-q"]).await;

    // Before the first commit there is nothing to compare with.
    fixture.enter("/diff");
    fixture
        .until("the diff has been shown", |app| {
            !super::support::entries(&app.state).is_empty()
        })
        .await;
    assert_eq!(fixture.entries(), ["status: · no uncommitted changes"]);

    git_in(&project, &["add", "."]).await;
    git_in(&project, &["commit", "-q", "-m", "first"]).await;
    std::fs::write(project.join("a.txt"), "one\n2\n").unwrap();
    std::fs::write(project.join("b.txt"), "new\n").unwrap();

    fixture.enter("/status");
    fixture
        .until("the status has been shown", |app| {
            super::support::entries(&app.state).len() == 2
        })
        .await;
    fixture.enter("/diff");
    fixture
        .until("the diff has been shown", |app| {
            super::support::entries(&app.state).len() == 3
        })
        .await;

    let shown = fixture.entries();
    assert_eq!(shown[1], "output: ## trunk\n M a.txt\n?? b.txt\n");
    assert_eq!(shown[2], "diff: 1 files");
    let rows = super::support::body(&fixture.app.state).join("\n");
    assert!(rows.contains("a.txt  +1 −1"), "{rows}");
    assert!(rows.contains("-two") && rows.contains("+2"), "{rows}");

    // The header learns the branch after a turn.
    fixture.fake.reply(Reply::new().text("Hello."));
    fixture.enter("hi");
    fixture
        .until("the branch is known", |app| {
            app.state.facts.branch.is_some()
        })
        .await;
    assert_eq!(fixture.app.state.facts.branch.as_deref(), Some("trunk"));
    fixture.until_idle().await;
}

#[tokio::test]
async fn mcp_says_when_there_are_no_servers() {
    let mut fixture = fixture(Options::default());
    fixture.enter("/mcp");
    assert!(
        fixture.entries()[0].starts_with("status: · no MCP servers are set up"),
        "{:?}",
        fixture.entries()
    );
}

#[tokio::test]
async fn leaving_does_not_wait_for_a_read_that_hangs() {
    let mut fixture = fixture(Options::default());
    // A read on a mount that no longer answers: it ends only when released.
    let (release, hung) = std::sync::mpsc::channel::<()>();
    fixture.app.side.spawn_blocking(move || {
        let _ = hung.recv();
    });

    let ending = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        fixture.app.finish(false),
    )
    .await
    .expect("leaving does not wait for the read");

    assert!(ending.is_ok());
    drop(release);
}

#[tokio::test]
async fn copy_without_an_answer_says_so_and_the_terminal_is_asked_when_no_program_copies() {
    let mut fixture = fixture(Options::default());
    fixture.enter("/copy");
    assert_eq!(
        fixture.entries(),
        ["status: · there is no answer to copy yet"]
    );

    fixture
        .app
        .handle(Incoming::Report(Report::CopyThroughTerminal(
            "the answer".to_owned(),
        )));

    assert_eq!(
        *fixture.terminal.lock().unwrap(),
        b"\x1b]52;c;dGhlIGFuc3dlcg==\x07"
    );
    let said = fixture.entries().last().unwrap().clone();
    assert!(
        said.starts_with("status: · asked the terminal to copy the last answer (10 characters)"),
        "{said}"
    );
}

#[tokio::test]
async fn every_input_goes_to_the_history_file_as_3x_kept_it() {
    let mut fixture = fixture(Options::default());
    let file = fixture.paths.code_input_history_file();
    fixture.fake.reply(Reply::new().text("Hello."));

    fixture.enter("explain main.go");
    fixture.until_idle().await;
    fixture.enter("/tokens");
    fixture.enter("/tokens");

    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        r#"["explain main.go","/tokens"]"#
    );
    assert_eq!(history::load(&file), ["explain main.go", "/tokens"]);
}

#[tokio::test]
async fn a_first_message_is_sent_as_soon_as_the_ui_is_up() {
    let mut fixture = fixture(Options {
        first_message: Some("summarise the README"),
        ..Options::default()
    });
    fixture.fake.reply(Reply::new().text("It is short."));
    fixture.until_idle().await;
    assert_eq!(
        fixture.entries(),
        ["user: summarise the README", "answer: It is short."]
    );
}

#[tokio::test]
async fn a_signal_stops_the_turn_and_the_named_session_is_saved_before_leaving() {
    let mut fixture = fixture(Options {
        session: Some("long-run"),
        ..Options::default()
    });
    fixture.fake.reply(Reply::new().text("So far so ").hangs());
    fixture.enter("hello");
    fixture
        .until("the answer has begun", |app| {
            super::support::entries(&app.state).len() == 2
        })
        .await;

    // What `run` does when the stop token fires.
    fixture.stop.cancel();
    fixture.app.leave();
    fixture
        .until("the turn has stopped", |app| app.has_left())
        .await;
    let sessions = fixture.sessions();
    let ending = fixture.app.finish(true).await.unwrap();

    assert!(ending.stopped_by_signal);
    assert_eq!(ending.saved_as.as_deref(), Some("long-run"));
    let session: Session<Message> = sessions.load("long-run").unwrap();
    let SessionData::Code(conversation) = session.data else {
        panic!("a code conversation is saved as one");
    };
    assert_eq!(conversation.transcript[1].content, "So far so");
}

#[tokio::test]
async fn a_session_that_cannot_be_written_is_reported_once_and_handed_back() {
    let mut fixture = fixture(Options {
        session: Some("blocked"),
        ..Options::default()
    });
    // A file where the sessions directory has to be.
    std::fs::write(fixture.paths.sessions_dir(), "in the way").unwrap();
    fixture.fake.reply(Reply::new().text("One."));
    fixture.fake.reply(Reply::new().text("Two."));

    fixture.enter("first");
    fixture.until_idle().await;
    fixture.enter("second");
    fixture.until_idle().await;

    let failures = fixture
        .entries()
        .iter()
        .filter(|entry| entry.starts_with("failure: Error: the session could not be saved"))
        .count();
    assert_eq!(failures, 1);
    fixture.enter("/quit");
    let ending = fixture.app.finish(false).await.unwrap();
    assert!(ending.unsaved.is_some());
    assert_eq!(ending.saved_as, None);
    assert_eq!(ending.engine.transcript().len(), 4);
}

// The scripted command is a line for a POSIX shell.
#[cfg(unix)]
#[tokio::test]
async fn the_model_explains_the_command_on_a_card_when_asked() {
    let mut fixture = fixture(Options {
        explains: true,
        ..Options::default()
    });
    fixture.fake.reply(Reply::new().tool_call(
        "call_1",
        "run_command",
        json!({"command": "touch made.txt"}).to_string(),
    ));
    fixture
        .fake
        .reply(Reply::new().text(
            json!({"score": 2, "summary": "creates an empty file", "risks": []}).to_string(),
        ));
    fixture.fake.reply(Reply::new().text("Done."));

    fixture.enter("make it");
    fixture.until_asked().await;
    fixture.answer('?');
    fixture
        .until("the explanation has arrived", |app| {
            super::support::body(&app.state)
                .iter()
                .any(|row| row.contains("creates an empty file"))
        })
        .await;

    assert!(fixture.app.state.card().is_some());
    assert!(!fixture.work_dir.join("made.txt").exists());
    let asked = &fixture.fake.requests()[1];
    assert!(asked.json, "the explanation is its own request");

    fixture.answer('y');
    fixture.until_idle().await;
    assert!(fixture.work_dir.join("made.txt").exists());
}

#[tokio::test]
async fn a_continued_conversation_is_on_screen_when_the_ui_starts() {
    let mut fixture = fixture(Options {
        mode: Mode::Chat,
        earlier: vec![
            ("user", "how much disk is free?".to_owned()),
            ("assistant", "Run `df -h`.".to_owned()),
            ("system", "The turn was cancelled.".to_owned()),
        ],
        opening_notice: Some("continuing last chat · ctrl+n for a new one"),
        ..Options::default()
    });
    assert_eq!(
        fixture.entries(),
        [
            "user: how much disk is free?",
            "answer: Run `df -h`.",
            "status: · The turn was cancelled.",
            "status: · continuing last chat · ctrl+n for a new one"
        ]
    );
    assert_eq!(fixture.app.state.facts.mode, "chat");
    assert_eq!(fixture.app.state.facts.project, None);

    // And it is what the model is sent when the conversation goes on.
    fixture.fake.reply(Reply::new().text("About 12 GB."));
    fixture.enter("and now?");
    fixture.until_idle().await;
    let sent: Vec<&str> = fixture.fake.requests()[0]
        .messages
        .iter()
        .map(|message| message.role.as_str())
        .collect();
    assert_eq!(sent, ["system", "user", "assistant", "user"]);
}

#[tokio::test]
async fn a_long_continued_conversation_opens_at_its_end_with_the_note_that_it_continues() {
    let earlier = (0..30)
        .flat_map(|turn| {
            [
                ("user", format!("question {turn}")),
                ("assistant", format!("answer {turn}")),
            ]
        })
        .collect();
    let mut fixture = fixture(Options {
        mode: Mode::Chat,
        earlier,
        opening_notice: Some("continuing last chat · ctrl+n for a new one"),
        ..Options::default()
    });

    let rows = super::support::screen(&fixture.app.state, 100, 30);

    // The last row above the rule over the input.
    assert_eq!(
        rows[26].trim(),
        "· continuing last chat · ctrl+n for a new one",
        "{rows:#?}"
    );
    assert!(rows[24].contains("answer 29"), "{rows:#?}");
    assert!(!rows.iter().any(|row| row.contains("question 0")));
    assert!(!rows[27].contains('↓'), "nothing is below: {}", rows[27]);
    // At the end already, Ctrl+D on the empty input leaves at once.
    fixture.app.dispatch(ctrl('d'));
    assert!(fixture.app.has_left());
}

#[tokio::test]
async fn help_taller_than_the_screen_opens_at_its_first_row() {
    use crate::conversation::state::Msg;

    for (width, height) in [(80, 24), (40, 12)] {
        let mut fixture = fixture(Options::default());
        fixture.app.dispatch(Msg::Resize(width, height));

        fixture.enter("/help");

        let rows = super::support::screen(&fixture.app.state, width, height);
        assert!(
            rows[2].trim_start().starts_with("command"),
            "{width}x{height}: {rows:#?}"
        );
        assert!(
            rows[3].trim_start().starts_with("/help"),
            "{width}x{height}: {rows:#?}"
        );
        assert!(fixture.app.state.rows_below() > 0, "{width}x{height}");
    }
}

#[tokio::test]
async fn quitting_during_a_turn_says_so_and_takes_no_more_keys() {
    let mut fixture = fixture(Options::default());
    fixture
        .fake
        .reply(Reply::new().text("An answer that ").hangs());
    fixture.enter("hello");
    fixture
        .until("the answer has begun", |app| {
            super::support::entries(&app.state).len() == 2
        })
        .await;

    fixture.enter("/quit");

    assert!(fixture.app.is_leaving());
    assert!(fixture.app.state.is_leaving());
    let rows = super::support::screen(&fixture.app.state, 100, 30);
    assert_eq!(rows[29], " leaving: waiting up to 10s for the turn to stop");
    fixture.enter("typed while leaving");
    assert!(fixture.app.state.editor.is_empty());
    fixture
        .until("the turn has stopped", |app| app.has_left())
        .await;
}

#[tokio::test]
async fn a_file_that_was_read_while_the_conversation_is_in_use_is_not_added_behind_its_back() {
    use crate::slash::attachment::Attachment;

    let mut fixture = fixture(Options::default());
    fixture
        .fake
        .reply(Reply::new().text("An answer that ").hangs());
    fixture.enter("hello");
    fixture
        .until("the answer has begun", |app| {
            super::support::entries(&app.state).len() == 2
        })
        .await;

    fixture.app.handle(Incoming::Report(Report::Read {
        path: "big.log".to_owned(),
        outcome: Ok(Attachment {
            shown: "big.log".to_owned(),
            text: "a line\n".to_owned(),
            cut: false,
        }),
    }));

    assert_eq!(
        unwrapped(fixture.entries().last().unwrap()),
        "status: ! big.log was not added: the conversation was in use when it had been read; \
         `/add` it again"
    );
    fixture.app.dispatch(key(KeyCode::Esc));
    fixture.until_idle().await;
    let engine = fixture.app.engine.as_ref().unwrap();
    assert!(
        engine
            .transcript()
            .iter()
            .all(|message| !message.content.contains("big.log"))
    );
}

#[tokio::test]
async fn a_message_sent_right_after_add_finds_the_file_in_the_conversation() {
    let mut fixture = fixture(Options::default());
    std::fs::write(fixture.work_dir.join("a.txt"), "alpha\n").unwrap();
    fixture.fake.reply(Reply::new().text("It says alpha."));

    // Both lines are in before the file has been read.
    fixture.enter("/add a.txt");
    fixture.enter("what does it say?");
    assert!(fixture.fake.requests().is_empty());
    fixture.until_idle().await;

    let sent: Vec<String> = fixture.fake.requests()[0]
        .messages
        .iter()
        .map(|message| message.text().into_owned())
        .collect();
    assert_eq!(sent.len(), 3, "{sent:#?}");
    assert!(sent[1].contains("the full contents of a.txt"), "{sent:#?}");
    assert_eq!(sent[2], "what does it say?");
    assert_eq!(fixture.entries().last().unwrap(), "answer: It says alpha.");
}

#[tokio::test]
async fn a_message_that_waits_for_a_file_can_be_cancelled_or_given_up_for_a_new_start() {
    use crate::slash::attachment::Attachment;

    // A file whose reading goes on for as long as the test needs: what
    // `/add` notes before it starts to read.
    let waiting = |app: &mut crate::conversation::runtime::App| app.reads_pending += 1;

    let mut fixture = fixture(Options::default());
    waiting(&mut fixture.app);
    fixture.enter("what does it say?");
    assert!(fixture.app.state.busy.is_some());
    fixture.enter("/tokens");
    assert_eq!(
        fixture.entries().last().unwrap(),
        "status: ! `/tokens` has to wait for the running turn: esc cancels it"
    );

    fixture.app.dispatch(key(KeyCode::Esc));

    assert!(fixture.app.state.busy.is_none());
    assert_eq!(
        fixture.entries().last().unwrap(),
        "status: · cancelled; the message was not sent"
    );
    // The file that arrives afterwards is added; no turn starts for it.
    fixture.app.handle(Incoming::Report(Report::Read {
        path: "a.txt".to_owned(),
        outcome: Ok(Attachment {
            shown: "a.txt".to_owned(),
            text: "alpha\n".to_owned(),
            cut: false,
        }),
    }));
    assert!(fixture.app.state.busy.is_none());
    assert!(fixture.fake.requests().is_empty());
    assert_eq!(fixture.app.engine.as_ref().unwrap().transcript().len(), 1);

    // Ctrl+N instead of Esc: the message is not carried into the new
    // conversation.
    let mut fixture = super::support::fixture(Options::default());
    waiting(&mut fixture.app);
    fixture.enter("what does it say?");
    fixture.app.dispatch(ctrl('n'));
    fixture.app.dispatch(typed('y'));
    assert!(fixture.app.state.busy.is_none());
    assert_eq!(fixture.entries(), ["status: · new conversation"]);
    fixture.app.handle(Incoming::Report(Report::Read {
        path: "a.txt".to_owned(),
        outcome: Err("cannot read a.txt: it is not a regular file".to_owned()),
    }));
    assert!(fixture.app.state.busy.is_none());
    assert!(fixture.fake.requests().is_empty());
}

// A named pipe is made with the system's `mkfifo`.
#[cfg(unix)]
#[tokio::test]
async fn add_refuses_a_named_pipe_without_waiting_for_a_writer() {
    let mut fixture = fixture(Options::default());
    let made = gpterminal_exec::Program::new("mkfifo")
        .arg(fixture.work_dir.join("pipe"))
        .output()
        .await
        .unwrap();
    assert!(made.success(), "{}", made.stderr_text());

    fixture.enter("/add pipe");
    // Nobody ever writes to the pipe: reading it would never come back.
    fixture
        .until("the pipe has been looked at", |app| {
            !super::support::entries(&app.state).is_empty()
        })
        .await;

    assert_eq!(
        fixture.entries(),
        ["failure: Error: cannot read pipe: it is not a regular file"]
    );
    assert!(fixture.app.engine.as_ref().unwrap().transcript().is_empty());
}

#[tokio::test]
async fn diff_says_what_status_says_about_a_directory_that_is_no_repository() {
    let mut fixture = fixture(Options::default());
    std::fs::write(fixture.work_dir.join("a.txt"), "one\n").unwrap();

    fixture.enter("/status");
    fixture.enter("/diff");
    fixture
        .until("both have answered", |app| {
            super::support::entries(&app.state).len() == 2
        })
        .await;

    let shown = fixture.entries();
    let status = shown
        .iter()
        .find_map(|entry| entry.strip_prefix("failure: Error: git status: "));
    let diff = shown
        .iter()
        .find_map(|entry| entry.strip_prefix("failure: Error: git diff: "));
    // The temporary directory is in no repository on any usual system.
    // Where it is in one, both commands answer for that repository.
    assert_eq!(diff, status, "{shown:#?}");
    assert!(
        !shown.iter().any(|entry| entry.contains("--no-index")),
        "{shown:#?}"
    );
}

/// The command may run the UI on any thread of its runtime.
const _: fn(crate::conversation::Launch) = |launch| {
    fn spawnable<T: Send>(_: T) {}
    spawnable(crate::conversation::run(launch));
};
