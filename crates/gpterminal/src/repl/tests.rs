//! The REPL driven by a script of lines: a scripted provider on one side,
//! a captured terminal on the other, the real engine and tool layer in a
//! workspace of the test's own in between.

use std::collections::VecDeque;
use std::fs;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use gpterminal_agent::engine::{Engine, Mode};
use gpterminal_ai::Usage;
use gpterminal_ai::fake::Reply;
use gpterminal_core::Failure;
use gpterminal_core::session::{Session, SessionData, SessionKind};
use gpterminal_core::settings::Effort;
use gpterminal_tui::conversation::KeepUnnamed;
use gpterminal_ui::Capture;
use serde::de::IgnoredAny;

use super::testing::{Rig, pipe, refused, terminal};
use super::{Lines, Read, Repl};
use crate::conversation::Services;
use crate::inline::{Approvals, Inline, Unattended};

/// Lines as a script gives them. What was typed during a turn comes only
/// from the real terminal's listener, which no test can type at: the
/// hand-over is checked by hand on a terminal.
struct Script {
    lines: VecDeque<Read>,
}

impl Script {
    fn of(lines: impl IntoIterator<Item = Read>) -> Script {
        Script {
            lines: lines.into_iter().collect(),
        }
    }
}

#[async_trait]
impl Lines for Script {
    async fn next(&mut self, _typed: String) -> Read {
        self.lines.pop_front().unwrap_or(Read::End)
    }
}

fn line(text: &str) -> Read {
    Read::Line(text.to_owned())
}

fn key(c: char) -> KeyEvent {
    KeyEvent::from(KeyCode::Char(c))
}

/// Runs a REPL of `mode` over `script` and returns its status.
async fn run(
    rig: &Rig,
    mode: Mode,
    script: &mut dyn Lines,
    prepare: impl FnOnce(&mut Engine),
    keep_unnamed: Option<KeepUnnamed>,
) -> anyhow::Result<ExitCode> {
    let inline = Inline::new(
        &rig.ctx,
        Approvals {
            yes: false,
            unattended: Unattended::Decline,
        },
    );
    let services = Services::new(&rig.ctx, |_| {});
    let setup = rig.setup(inline.approver());
    let models = setup.client.clone();
    let mut engine = Engine::new(mode, setup);
    prepare(&mut engine);
    Repl::new(
        &rig.ctx,
        &inline,
        &services,
        engine,
        models,
        rig.root(),
        keep_unnamed,
    )
    .run(script, None, true)
    .await
}

fn status_of(result: anyhow::Result<ExitCode>) -> ExitCode {
    result.expect("the REPL ends without an error")
}

#[tokio::test]
async fn messages_go_to_the_model_and_slash_commands_to_the_conversation() {
    let rig = Rig::new(Capture::new(pipe(), terminal()));
    let usage = Usage {
        input: 1_200,
        output: 30,
        ..Usage::default()
    };
    rig.fake
        .reply(Reply::new().text("First answer.").usage(usage));
    rig.fake
        .reply(Reply::new().text("Second answer.").usage(usage));
    let mut script = Script::of([
        line("hello"),
        line("/effort high"),
        line("/nonsense"),
        line("   "),
        line("again"),
        line("/tokens"),
    ]);
    let status = run(&rig, Mode::Code, &mut script, |_| {}, None).await;

    assert_eq!(status_of(status), ExitCode::SUCCESS);
    assert_eq!(rig.asked(), ["hello", "again"]);
    let requests = rig.fake.requests();
    assert_eq!(requests[0].effort, Effort::None);
    assert_eq!(requests[1].effort, Effort::High, "the session's effort");
    assert_eq!(rig.capture.out(), "First answer.\nSecond answer.\n");
    let err = rig.err();
    assert!(err.contains("effort set to high for this session"), "{err}");
    assert!(err.contains("Error: unknown command `/nonsense`"), "{err}");
    assert!(err.contains("input     2.4k tokens"), "{err}");
    assert!(
        err.contains("cost      no price is known for this model"),
        "{err}"
    );
    assert!(err.contains("requests  2 model calls"), "{err}");
}

#[tokio::test]
async fn a_bare_exit_leaves_as_it_does_in_the_full_screen_ui() {
    let rig = Rig::new(Capture::new(pipe(), terminal()));
    rig.fake.reply(Reply::new().text("Answer."));
    let mut script = Script::of([line("question"), line("exit"), line("never sent")]);
    let status = run(&rig, Mode::Chat, &mut script, |_| {}, None).await;

    assert_eq!(status_of(status), ExitCode::SUCCESS);
    assert_eq!(rig.asked(), ["question"]);
}

#[tokio::test]
async fn ctrl_c_at_an_empty_prompt_leaves_only_when_pressed_twice_in_a_row() {
    let rig = Rig::new(Capture::new(pipe(), terminal()));
    let mut script = Script::of([
        Read::Interrupted,
        line("/help"),
        Read::Interrupted,
        Read::Interrupted,
        line("never read"),
    ]);
    let status = run(&rig, Mode::Chat, &mut script, |_| {}, None).await;

    assert_eq!(status_of(status), ExitCode::SUCCESS);
    // One Ctrl-C and a line in between is no way out; two in a row are.
    assert_eq!(script.lines.len(), 1, "the REPL left at the second Ctrl-C");
    let err = rig.err();
    assert_eq!(
        err.matches("press ctrl+c again or ctrl+d to leave").count(),
        2
    );
    assert!(err.contains("/compact"), "help lists the commands: {err}");
    assert!(rig.fake.requests().is_empty());
}

#[tokio::test]
async fn a_named_session_is_saved_after_every_turn_that_stored_something() {
    let rig = Rig::new(Capture::plain());
    rig.fake.reply(Reply::new().text("Noted."));
    rig.fake.reply(Reply::failure(refused()));
    let mut script = Script::of([line("remember this"), line("and this")]);
    let status = run(
        &rig,
        Mode::Code,
        &mut script,
        |engine| engine.name_session("work"),
        None,
    )
    .await;

    // A failed turn is reported and the REPL goes on to the end.
    assert_eq!(status_of(status), ExitCode::SUCCESS);
    assert!(
        rig.err().contains("the request was refused"),
        "{}",
        rig.err()
    );
    let saved: Session<IgnoredAny> = rig.sessions().load("work").expect("saved");
    assert_eq!(saved.kind(), SessionKind::Code);
    let SessionData::Code(conversation) = saved.data else {
        panic!("a code session");
    };
    let shown: Vec<&str> = conversation
        .transcript
        .iter()
        .map(|message| message.content.as_str())
        .collect();
    assert_eq!(shown, ["remember this", "Noted."]);
}

#[tokio::test]
async fn an_unnamed_chat_is_handed_to_its_keeper_and_a_failed_keep_is_the_error() {
    let rig = Rig::new(Capture::plain());
    rig.fake.reply(Reply::new().text("One."));
    rig.fake.reply(Reply::new().text("Two."));
    let kept = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&kept);
    let keeper: KeepUnnamed = Box::new(move |engine: &Engine| {
        seen.lock().expect("lock").push(engine.transcript().len());
        Err(Failure::new("the disk is full"))
    });
    let mut script = Script::of([line("first"), line("second")]);
    let status = run(&rig, Mode::Chat, &mut script, |_| {}, Some(keeper)).await;

    assert_eq!(*kept.lock().expect("lock"), [2, 4]);
    let error = status.expect_err("what could not be kept is the error");
    assert!(error.to_string().contains("the disk is full"));
    // Said once, not after every turn.
    assert_eq!(
        rig.err()
            .matches("the conversation could not be saved")
            .count(),
        1
    );
}

#[tokio::test]
async fn q_at_an_approval_prompt_ends_the_repl_with_status_1() {
    let rig = Rig::new(Capture::with_keys(pipe(), terminal(), [key('q')]));
    rig.fake.reply(Reply::new().tool_call(
        "call-1",
        "write_file",
        r#"{"path":"notes.txt","content":"hello\n"}"#,
    ));
    let mut script = Script::of([line("write the notes"), line("not reached")]);
    let status = run(&rig, Mode::Code, &mut script, |_| {}, None).await;

    assert_eq!(status_of(status), ExitCode::FAILURE);
    assert!(!rig.project.path().join("notes.txt").exists());
    assert_eq!(script.lines.len(), 1);
}

#[tokio::test]
async fn ctrl_c_at_an_approval_prompt_ends_the_turn_and_the_conversation_goes_on() {
    let rig = Rig::new(Capture::with_keys(
        pipe(),
        terminal(),
        [KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)],
    ));
    rig.fake.reply(Reply::new().tool_call(
        "call-1",
        "write_file",
        r#"{"path":"notes.txt","content":"hello\n"}"#,
    ));
    rig.fake.reply(Reply::new().text("Then I leave them."));
    let mut script = Script::of([line("write the notes"), line("never mind")]);
    let status = run(
        &rig,
        Mode::Code,
        &mut script,
        |engine| engine.name_session("notes"),
        None,
    )
    .await;

    assert_eq!(status_of(status), ExitCode::SUCCESS);
    assert!(!rig.project.path().join("notes.txt").exists());
    assert_eq!(rig.asked(), ["write the notes", "never mind"]);
    assert_eq!(rig.capture.out(), "Then I leave them.\n");
    let err = rig.err();
    assert!(err.contains("Create notes.txt?  no (interrupted)"), "{err}");
    let saved: Session<IgnoredAny> = rig.sessions().load("notes").expect("saved");
    let SessionData::Code(conversation) = saved.data else {
        panic!("a code session");
    };
    assert_eq!(
        conversation
            .transcript
            .last()
            .map(|message| message.content.as_str()),
        Some("Then I leave them.")
    );
}

#[tokio::test]
async fn clear_asks_first_and_add_puts_a_file_before_the_model() {
    let rig = Rig::new(Capture::with_keys(pipe(), terminal(), [key('y')]));
    fs::write(rig.project.path().join("notes.txt"), "the ratchet\n").expect("write");
    rig.fake.reply(Reply::new().text("Hello."));
    rig.fake.reply(Reply::new().text("It is the ratchet."));
    let mut script = Script::of([
        line("hello"),
        line("/clear"),
        line("/add notes.txt"),
        line("/add ../outside.txt"),
        line("what is in it?"),
    ]);
    let status = run(&rig, Mode::Code, &mut script, |_| {}, None).await;

    assert_eq!(status_of(status), ExitCode::SUCCESS);
    let requests = rig.fake.requests();
    let last: Vec<String> = requests[1]
        .messages
        .iter()
        .map(|message| message.text().into_owned())
        .collect();
    assert_eq!(
        last.len(),
        3,
        "the system prompt, the file and the question"
    );
    assert!(
        last[1].starts_with("Here are the full contents of notes.txt for reference:"),
        "{}",
        last[1]
    );
    assert!(last[1].contains("the ratchet"));
    assert_eq!(last[2], "what is in it?");
    let err = rig.err();
    assert!(err.contains("Clear the conversation?  yes"), "{err}");
    assert!(err.contains("conversation cleared"), "{err}");
    assert!(
        err.contains("added notes.txt to the conversation (1 line)"),
        "{err}"
    );
}

#[tokio::test]
async fn save_names_the_session_and_will_not_take_the_name_of_another() {
    let rig = Rig::new(Capture::plain());
    rig.fake.reply(Reply::new().text("Hi."));
    let mut other = Session::new("taken", SessionData::Chat(Default::default()));
    rig.sessions()
        .save::<gpterminal_ai::Message>(&mut other)
        .expect("another session");
    let mut script = Script::of([
        line("hi"),
        line("/save taken"),
        line("/save ..."),
        line("/save mine"),
    ]);
    let status = run(&rig, Mode::Chat, &mut script, |_| {}, None).await;

    assert_eq!(status_of(status), ExitCode::SUCCESS);
    let err = rig.err();
    assert!(
        err.contains("a session named taken exists already"),
        "{err}"
    );
    // A name that is no session name is refused, and the REPL goes on.
    assert!(err.contains("session name cannot be empty"), "{err}");
    assert!(err.contains("saved session mine"), "{err}");
    let mine: Session<IgnoredAny> = rig.sessions().load("mine").expect("saved");
    assert_eq!(mine.kind(), SessionKind::Chat);
    let taken: Session<IgnoredAny> = rig.sessions().load("taken").expect("kept");
    let SessionData::Chat(conversation) = taken.data else {
        panic!("a chat");
    };
    assert!(conversation.transcript.is_empty(), "left as it was");
}

#[tokio::test]
async fn model_is_checked_against_the_providers_list() {
    let rig = Rig::new(Capture::plain());
    rig.fake.reply(Reply::new().text("Fine."));
    let mut script = Script::of([
        line("/model test-lage"),
        line("/model test-large"),
        line("go"),
    ]);
    let status = run(&rig, Mode::Chat, &mut script, |_| {}, None).await;

    assert_eq!(status_of(status), ExitCode::SUCCESS);
    let err = rig.err();
    assert!(
        err.contains("the provider has no model named test-lage"),
        "{err}"
    );
    assert!(err.contains("did you mean test-large?"), "{err}");
    assert!(
        err.contains("model set to test-large for this session"),
        "{err}"
    );
    assert_eq!(rig.fake.requests()[0].model, "test-large");
}

#[tokio::test]
async fn undo_puts_back_what_the_assistant_wrote() {
    let rig = Rig::new(Capture::with_keys(pipe(), terminal(), [key('y')]));
    let notes = rig.project.path().join("notes.txt");
    fs::write(&notes, "before\n").expect("write");
    rig.fake.reply(Reply::new().tool_call(
        "call-1",
        "write_file",
        r#"{"path":"notes.txt","content":"after\n"}"#,
    ));
    rig.fake.reply(Reply::new().text("Written."));
    let mut script = Script::of([line("change the notes"), line("/undo"), line("/undo")]);
    let status = run(&rig, Mode::Code, &mut script, |_| {}, None).await;

    assert_eq!(status_of(status), ExitCode::SUCCESS);
    assert_eq!(fs::read_to_string(&notes).expect("read"), "before\n");
    let err = rig.err();
    assert!(err.contains("put back 1 file"), "{err}");
    assert!(err.contains("nothing to undo"), "{err}");
}

/// Lines as a script gives them, with the notes edited by hand before the
/// first `/undo` is read.
struct EditedBeforeUndo {
    script: Script,
    notes: std::path::PathBuf,
}

#[async_trait]
impl Lines for EditedBeforeUndo {
    async fn next(&mut self, typed: String) -> Read {
        let next = self.script.next(typed).await;
        if next == line("/undo") {
            fs::write(&self.notes, "after\nand by hand\n").expect("write");
        }
        next
    }
}

#[tokio::test]
async fn undo_leaves_a_file_edited_since_the_assistant_wrote_it() {
    let rig = Rig::new(Capture::with_keys(pipe(), terminal(), [key('y')]));
    let notes = rig.project.path().join("notes.txt");
    rig.fake.reply(Reply::new().tool_call(
        "call-1",
        "write_file",
        r#"{"path":"notes.txt","content":"after\n"}"#,
    ));
    rig.fake.reply(Reply::new().text("Written."));
    let mut script = EditedBeforeUndo {
        script: Script::of([line("take notes"), line("/undo")]),
        notes: notes.clone(),
    };
    let status = run(&rig, Mode::Code, &mut script, |_| {}, None).await;

    assert_eq!(status_of(status), ExitCode::SUCCESS);
    assert_eq!(
        fs::read_to_string(&notes).expect("read"),
        "after\nand by hand\n"
    );
    // The line is wrapped to the terminal's width.
    let said = rig.err().split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        said.contains(&format!(
            "nothing was undone: {} changed after the assistant wrote it, and was left as it is",
            rig.root().join("notes.txt").display()
        )),
        "{said}"
    );
}
