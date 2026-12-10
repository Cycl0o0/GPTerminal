//! The rules of the interface, one message at a time.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use gpterminal_agent::approval::{
    Approval, ApprovalRequest, CommandRequest, FetchRequest, FileWriteRequest,
};
use gpterminal_agent::events::{Event, Notice, TurnEnd};
use gpterminal_agent::slash::Command;
use gpterminal_agent::toolbox::{ToolOutcome, ToolStatus};
use gpterminal_ai::{AiError, ApiError, StopReason};
use gpterminal_core::settings::{Effort, ProviderKind};
use gpterminal_exec::classify;
use gpterminal_ui::components::Status;

use super::support::{alt, body, ctrl, entries, key, state, text_of, type_text, typed};
use crate::conversation::card::{Asked, QUIET};
use crate::conversation::editor::Editor;
use crate::conversation::state::{Doing, Effect, Msg, State};
use crate::conversation::transcript::Entry;

fn text(delta: &str) -> Msg {
    Msg::Agent(Event::Text {
        delta: delta.to_owned(),
    })
}

fn finished(end: TurnEnd) -> Msg {
    Msg::Agent(Event::Finished { end })
}

/// Sends `message` as the user would and returns the state mid-turn.
fn asking(message: &str) -> (State, Instant) {
    let (mut state, now) = state(80, 24);
    type_text(&mut state, message, now);
    assert_eq!(
        state.update(key(KeyCode::Enter), now),
        [Effect::Remember, Effect::Send(message.to_owned())]
    );
    (state, now)
}

fn command(line: &str) -> ApprovalRequest {
    ApprovalRequest::Command(CommandRequest {
        verdict: classify(line),
        cwd: PathBuf::from("/work/project"),
        outside_paths: Vec::new(),
    })
}

fn started_tool(state: &mut State, now: Instant, id: &str, name: &str, arguments: &str) {
    state.update(
        Msg::Agent(Event::ToolStarted {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments: arguments.to_owned(),
        }),
        now,
    );
}

fn outcome(status: ToolStatus, text: &str) -> ToolOutcome {
    ToolOutcome {
        status,
        text: text.to_owned(),
        duration: Duration::from_millis(400),
        exit_code: None,
    }
}

/// A turn that asks to run `line`, with the card on screen since `now`.
fn asked(line: &str) -> (State, Instant) {
    let (mut state, now) = asking("do it");
    let arguments = format!(r#"{{"command":"{line}"}}"#);
    started_tool(&mut state, now, "call_1", "run_command", &arguments);
    state.update(
        Msg::Asked {
            id: 7,
            request: command(line),
        },
        now,
    );
    (state, now)
}

#[test]
fn enter_sends_the_message_and_shows_it() {
    let (state, _) = asking("refactor the logging module");
    assert_eq!(entries(&state), ["user: refactor the logging module"]);
    assert!(state.editor.is_empty());
    assert_eq!(state.busy.as_ref().unwrap().doing, Doing::Asking);
}

#[test]
fn enter_on_an_empty_input_does_nothing() {
    let (mut state, now) = state(80, 24);
    assert!(state.update(key(KeyCode::Enter), now).is_empty());
    type_text(&mut state, "   ", now);
    assert!(state.update(key(KeyCode::Enter), now).is_empty());
    assert_eq!(state.editor.text(), "   ");
    assert!(entries(&state).is_empty());
}

#[test]
fn alt_enter_and_ctrl_j_start_a_new_line() {
    let (mut state, now) = state(80, 24);
    type_text(&mut state, "one", now);
    assert!(state.update(alt(KeyCode::Enter), now).is_empty());
    type_text(&mut state, "two", now);
    assert!(state.update(ctrl('j'), now).is_empty());
    type_text(&mut state, "three", now);
    assert_eq!(state.editor.text(), "one\ntwo\nthree");
    assert_eq!(state.geometry().unwrap().input, 3);
}

#[test]
fn typing_never_scrolls_the_transcript() {
    let (mut state, now) = asking("hello");
    for row in 0..60 {
        state.update(text(&format!("row {row}\n\n")), now);
    }
    state.update(key(KeyCode::PageUp), now);
    let seen = body(&state);
    assert!(state.rows_below() > 0);

    // The keys bubbles' viewport bound to scrolling in 3.x.
    type_text(&mut state, "kkk jb ufdhl", now);

    assert_eq!(body(&state), seen);
    assert_eq!(state.editor.text(), "kkk jb ufdhl");
}

#[test]
fn the_view_follows_the_end_until_the_user_scrolls_up() {
    let (mut state, now) = asking("hello");
    for row in 0..60 {
        state.update(text(&format!("row {row}\n\n")), now);
    }
    assert_eq!(state.rows_below(), 0);
    assert!(body(&state).iter().any(|row| row.contains("row 59")));

    state.update(Msg::Wheel(-3), now);
    let seen = body(&state);
    assert_eq!(state.rows_below(), 3);
    assert!(!state.has_unseen());

    state.update(text("row 60\n\n"), now);
    assert_eq!(body(&state), seen, "new output does not move the view");
    assert!(state.has_unseen());

    state.update(key(KeyCode::PageDown), now);
    assert_eq!(state.rows_below(), 0);
    assert!(!state.has_unseen());
    assert!(body(&state).iter().any(|row| row.contains("row 60")));
}

#[test]
fn esc_cancels_a_running_turn_and_never_quits() {
    let (mut state, now) = state(80, 24);
    assert!(state.update(key(KeyCode::Esc), now).is_empty());

    let (mut state, now) = asking("hello");
    assert_eq!(state.update(key(KeyCode::Esc), now), [Effect::Cancel]);
    assert!(state.busy.as_ref().unwrap().cancelling);
    // Asked once; a second Esc does not ask again.
    assert!(state.update(key(KeyCode::Esc), now).is_empty());

    let (mut state, now) = asking("hello");
    assert_eq!(state.update(ctrl('x'), now), [Effect::Cancel]);
}

#[test]
fn cancelling_stays_shown_whatever_the_turn_reports_meanwhile() {
    let (mut state, now) = asking("hello");
    state.update(key(KeyCode::Esc), now);
    started_tool(&mut state, now, "call_1", "read_file", "{}");
    state.update(text("more"), now);
    assert!(state.busy.as_ref().unwrap().cancelling);
    assert!(body(&state).last().unwrap().contains("cancelling"));
}

#[test]
fn ctrl_c_cancels_then_clears_then_quits_on_the_second_press() {
    let (mut state, now) = asking("hello");
    type_text(&mut state, "next", now);
    assert_eq!(state.update(ctrl('c'), now), [Effect::Cancel]);
    assert_eq!(
        state.editor.text(),
        "next",
        "type-ahead survives the cancel"
    );
    state.update(Msg::Idle(super::support::facts()), now);

    assert!(state.update(ctrl('c'), now).is_empty());
    assert!(state.editor.is_empty());
    assert_eq!(state.update(ctrl('c'), now), [Effect::Quit]);
}

#[test]
fn one_ctrl_c_on_an_empty_input_only_says_how_to_quit() {
    let (mut state, now) = state(80, 24);
    assert!(state.update(ctrl('c'), now).is_empty());
    assert_eq!(
        state.flash.as_ref().unwrap().text,
        "press ctrl+c again to quit"
    );
    // Another key in between starts the count again.
    state.update(typed('a'), now);
    state.update(key(KeyCode::Backspace), now);
    assert!(state.update(ctrl('c'), now).is_empty());
    assert_eq!(state.update(ctrl('c'), now), [Effect::Quit]);
}

#[test]
fn ctrl_d_quits_on_an_empty_input_and_deletes_in_a_filled_one() {
    let (mut state, now) = state(80, 24);
    type_text(&mut state, "ab", now);
    state.update(key(KeyCode::Left), now);
    assert!(state.update(ctrl('d'), now).is_empty());
    assert_eq!(state.editor.text(), "a");
    state.update(key(KeyCode::Backspace), now);
    assert_eq!(state.update(ctrl('d'), now), [Effect::Quit]);
}

#[test]
fn ctrl_d_that_scrolled_to_the_end_does_not_quit_on_the_next_press() {
    let (mut state, now) = asking("hello");
    for row in 0..60 {
        state.update(text(&format!("row {row}\n\n")), now);
    }
    state.update(finished(TurnEnd::Complete), now);
    state.update(Msg::Idle(super::support::facts()), now);
    state.update(ctrl('u'), now);
    assert!(state.rows_below() > 0);

    assert!(state.update(ctrl('d'), now).is_empty());
    assert_eq!(state.rows_below(), 0);
    assert!(
        state.update(ctrl('d'), now).is_empty(),
        "the press after the one that reached the end"
    );
    assert_eq!(state.update(ctrl('d'), now), [Effect::Quit]);
}

#[test]
fn exit_typed_alone_leaves_as_in_3x() {
    let (mut state, now) = state(80, 24);
    type_text(&mut state, " Exit ", now);
    assert_eq!(
        state.update(key(KeyCode::Enter), now),
        [Effect::Remember, Effect::Quit]
    );
    assert!(entries(&state).is_empty());
}

#[test]
fn a_message_typed_during_a_turn_is_kept_and_enter_says_why_it_waits() {
    let (mut state, now) = asking("first");
    type_text(&mut state, "second", now);
    assert!(state.update(key(KeyCode::Enter), now).is_empty());
    assert_eq!(state.editor.text(), "second");
    assert_eq!(
        state.flash.as_ref().unwrap().text,
        "a turn is running: esc cancels it"
    );
}

#[test]
fn a_slash_line_is_a_command_and_a_mistyped_one_is_an_error_not_a_message() {
    let (mut state, now) = state(80, 24);
    type_text(&mut state, "/effort high", now);
    assert_eq!(
        state.update(key(KeyCode::Enter), now),
        [
            Effect::Remember,
            Effect::Run(Command::Effort(Some(Effort::High)))
        ]
    );

    type_text(&mut state, "/effort bogus", now);
    assert_eq!(state.update(key(KeyCode::Enter), now), [Effect::Remember]);
    assert_eq!(
        entries(&state),
        [
            "failure: Error: `/effort` does not take `bogus` /   hint: `/effort` takes one of: none, \
          minimal, low, medium, high, max"
        ]
    );
    assert!(state.busy.is_none(), "nothing was sent to the model");

    type_text(&mut state, "/q", now);
    assert_eq!(
        state.update(key(KeyCode::Enter), now),
        [Effect::Remember, Effect::Quit]
    );
}

#[test]
fn a_message_that_begins_with_a_space_may_begin_with_a_slash() {
    let (mut state, now) = state(80, 24);
    type_text(&mut state, " /etc/hosts is odd", now);
    assert_eq!(
        state.update(key(KeyCode::Enter), now),
        [
            Effect::Remember,
            Effect::Send("/etc/hosts is odd".to_owned())
        ]
    );
}

#[test]
fn the_command_list_opens_on_a_slash_and_enter_runs_the_selected_command() {
    let (mut state, now) = state(80, 24);
    type_text(&mut state, "/to", now);
    let menu = state.menu.as_ref().unwrap();
    assert_eq!(menu.items.len(), 1);
    assert_eq!(menu.items[0].label, "/tokens");
    assert_eq!(state.geometry().unwrap().menu, 1);

    assert_eq!(
        state.update(key(KeyCode::Enter), now),
        [Effect::Remember, Effect::Run(Command::Tokens)]
    );
    assert!(state.menu.is_none());
    assert!(state.editor.is_empty());
}

#[test]
fn tab_completes_a_command_and_offers_its_values() {
    let (mut state, now) = state(80, 24);
    type_text(&mut state, "/ap", now);
    assert!(state.update(key(KeyCode::Tab), now).is_empty());
    assert_eq!(state.editor.text(), "/approval ");
    let values: Vec<&str> = state
        .menu
        .as_ref()
        .unwrap()
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    assert_eq!(values, ["plan", "default", "auto-edit", "yolo"]);

    state.update(key(KeyCode::Down), now);
    state.update(key(KeyCode::Down), now);
    assert_eq!(
        state.update(key(KeyCode::Enter), now),
        [
            Effect::Remember,
            Effect::Run(Command::Approval(Some(
                gpterminal_core::settings::ApprovalMode::AutoEdit
            )))
        ]
    );
}

#[test]
fn esc_closes_the_list_without_cancelling_anything() {
    let (mut state, now) = asking("hello");
    type_text(&mut state, "/", now);
    assert!(state.menu.is_some());
    assert!(state.update(key(KeyCode::Esc), now).is_empty());
    assert!(state.menu.is_none());
    assert!(!state.busy.as_ref().unwrap().cancelling);
    // It opens again when the input changes.
    state.update(typed('h'), now);
    assert!(state.menu.is_some());
}

#[test]
fn an_at_sign_asks_for_paths_and_the_answer_for_the_current_prefix_is_listed() {
    let (mut state, now) = state(80, 24);
    assert_eq!(
        type_text(&mut state, "see @sr", now),
        [
            Effect::ListPaths(String::new()),
            Effect::ListPaths("s".to_owned()),
            Effect::ListPaths("sr".to_owned())
        ]
    );
    // An answer for a prefix that was typed past is dropped.
    state.update(
        Msg::Paths {
            partial: "s".to_owned(),
            matches: vec!["setup.py".to_owned(), "src/".to_owned()],
        },
        now,
    );
    assert!(state.menu.is_none());

    state.update(
        Msg::Paths {
            partial: "sr".to_owned(),
            matches: vec!["src/".to_owned()],
        },
        now,
    );
    assert_eq!(state.menu.as_ref().unwrap().items[0].insert, "src/");

    // A directory is completed without a space, and its entries asked for.
    assert_eq!(
        state.update(key(KeyCode::Enter), now),
        [Effect::ListPaths("src/".to_owned())]
    );
    assert_eq!(state.editor.text(), "see @src/");
}

#[test]
fn a_reply_shown_while_an_answer_streams_leaves_the_answer_whole() {
    let (mut state, now) = asking("hello");
    state.update(text("Hello"), now);
    state.update(
        Msg::Show(vec![Entry::Status(Status::caution(
            "`/undo` has to wait for the running turn: esc cancels it",
        ))]),
        now,
    );
    state.update(text(", world"), now);
    state.update(finished(TurnEnd::Complete), now);

    let entries = entries(&state);
    assert_eq!(entries.len(), 3, "{entries:?}");
    assert_eq!(entries[1], "answer: Hello, world");
    assert!(entries[2].starts_with("status: "), "{entries:?}");
}

#[test]
fn up_recalls_what_was_sent_before() {
    let (mut state, now) = asking("first message");
    state.update(finished(TurnEnd::Complete), now);
    state.update(Msg::Idle(super::support::facts()), now);
    state.update(key(KeyCode::Up), now);
    assert_eq!(state.editor.text(), "first message");
    state.update(key(KeyCode::Down), now);
    assert!(state.editor.is_empty());
}

#[test]
fn reasoning_arrives_in_pieces_and_is_one_entry_before_the_answer() {
    let (mut state, now) = asking("hello");
    for delta in ["Let me ", "think ", "about it."] {
        state.update(
            Msg::Agent(Event::Thinking {
                delta: delta.to_owned(),
            }),
            now,
        );
    }
    assert_eq!(state.busy.as_ref().unwrap().doing, Doing::Thinking);
    assert!(body(&state).iter().any(|row| row.contains("thinking… 0s")));

    let later = now + Duration::from_secs(6);
    state.update(text("The answer."), later);

    assert_eq!(
        entries(&state),
        [
            "user: hello",
            "thought: Let me think about it.",
            "answer: The answer."
        ]
    );
    let rows = body(&state);
    assert!(rows.iter().any(|row| row.trim() == "thought for 6s"));
    assert!(!rows.iter().any(|row| row.contains("Let me think")));

    state.update(ctrl('t'), later);
    assert!(
        body(&state)
            .iter()
            .any(|row| row.contains("Let me think about it."))
    );
}

#[test]
fn the_answer_is_drawn_as_markdown_while_it_streams() {
    let (mut state, now) = asking("hello");
    for delta in ["Some **bo", "ld** text and `co", "de`.\n\n- an item"] {
        state.update(text(delta), now);
    }
    let rows = body(&state);
    assert!(
        rows.iter()
            .any(|row| row.trim() == "Some bold text and code.")
    );
    assert!(rows.iter().any(|row| row.trim() == "• an item"));
    let streamed = rows.clone();

    state.update(finished(TurnEnd::Complete), now);
    state.update(Msg::Idle(super::support::facts()), now);

    assert_eq!(
        body(&state)[..streamed.len() - 2],
        streamed[..streamed.len() - 2],
        "the finished answer is where the streamed one was"
    );
}

#[test]
fn a_tool_call_keeps_its_arguments_and_shows_how_it_really_ended() {
    let (mut state, now) = asking("go");
    state.update(text("I'll look."), now);
    started_tool(
        &mut state,
        now,
        "a",
        "read_file",
        r#"{"path":"src/log.rs"}"#,
    );
    assert_eq!(
        state.busy.as_ref().unwrap().doing,
        Doing::Tool("read_file".to_owned())
    );
    state.update(
        Msg::Agent(Event::ToolFinished {
            id: "a".to_owned(),
            name: "read_file".to_owned(),
            // What read_file returns: a heading, then the lines.
            outcome: outcome(
                ToolStatus::Ok,
                "File: src/log.rs (lines 1-3 of 3)\n\none\ntwo\nthree",
            ),
        }),
        now,
    );
    started_tool(
        &mut state,
        now,
        "b",
        "run_command",
        r#"{"command":"make test"}"#,
    );
    state.update(
        Msg::Agent(Event::ToolFinished {
            id: "b".to_owned(),
            name: "run_command".to_owned(),
            // As the tool layer reports a command that ran and failed: done,
            // with the status it exited with.
            outcome: ToolOutcome {
                exit_code: Some(2),
                ..outcome(
                    ToolStatus::Ok,
                    "Command: make test\nExit code: 2\nOutput:\nFAILED",
                )
            },
        }),
        now,
    );
    started_tool(&mut state, now, "d", "run_command", r#"{"command":"ls"}"#);
    state.update(
        Msg::Agent(Event::ToolFinished {
            id: "d".to_owned(),
            name: "run_command".to_owned(),
            outcome: ToolOutcome {
                exit_code: Some(0),
                ..outcome(ToolStatus::Ok, "Command: ls\nExit code: 0\nOutput:\na.txt")
            },
        }),
        now,
    );
    started_tool(
        &mut state,
        now,
        "c",
        "write_file",
        r#"{"path":"a.txt","content":"x"}"#,
    );
    state.update(
        Msg::Agent(Event::ToolFinished {
            id: "c".to_owned(),
            name: "write_file".to_owned(),
            outcome: outcome(ToolStatus::Denied, "Error: the user declined"),
        }),
        now,
    );

    let rows = body(&state);
    let line = |name: &str| {
        rows.iter()
            .find(|row| row.contains(name))
            .unwrap_or_else(|| panic!("no row for {name}"))
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    assert_eq!(line("read_file"), "⏵ read_file src/log.rs 3 lines");
    assert_eq!(line("make test"), "✗ run_command make test exit 2");
    assert_eq!(line("exit 0"), "⏵ run_command ls exit 0");
    assert_eq!(line("write_file"), "! write_file a.txt the user declined");
    assert_eq!(entries(&state)[1], "answer: I'll look.");
}

#[test]
fn tool_detail_shows_the_whole_input_and_output_of_every_call() {
    let (mut state, now) = asking("go");
    started_tool(
        &mut state,
        now,
        "a",
        "read_file",
        r#"{"path":"src/log.rs"}"#,
    );
    state.update(
        Msg::Agent(Event::ToolFinished {
            id: "a".to_owned(),
            name: "read_file".to_owned(),
            outcome: outcome(ToolStatus::Ok, "fn main() {}\n// the end"),
        }),
        now,
    );
    assert!(!body(&state).iter().any(|row| row.contains("fn main")));

    state.update(ctrl('o'), now);

    let rows = body(&state);
    assert!(
        rows.iter()
            .any(|row| row.contains(r#""path": "src/log.rs""#))
    );
    assert!(rows.iter().any(|row| row.trim() == "│ fn main() {}"));
    assert!(rows.iter().any(|row| row.trim() == "│ // the end"));
}

#[test]
fn a_running_command_shows_the_end_of_what_it_prints() {
    let (mut state, now) = asking("go");
    started_tool(&mut state, now, "a", "run_command", r#"{"command":"make"}"#);
    for row in 1..=8 {
        state.update(
            Msg::Agent(Event::ToolOutput {
                id: "a".to_owned(),
                chunk: format!("step {row}\n"),
            }),
            now,
        );
    }
    let rows = body(&state);
    assert!(!rows.iter().any(|row| row.trim() == "step 3"));
    for row in 4..=8 {
        assert!(
            rows.iter()
                .any(|shown| shown.trim() == format!("step {row}"))
        );
    }
}

#[test]
fn a_cancelled_turn_keeps_what_had_arrived_and_says_so() {
    let (mut state, now) = asking("hello");
    state.update(text("Half an ans"), now);
    state.update(key(KeyCode::Esc), now);
    state.update(finished(TurnEnd::Cancelled), now);
    state.update(Msg::Idle(super::support::facts()), now);

    assert_eq!(
        entries(&state),
        [
            "user: hello",
            "answer: Half an ans",
            "status: · cancelled; what had arrived is kept"
        ]
    );
    assert!(state.busy.is_none());
}

#[test]
fn a_failed_turn_leaves_an_error_block_with_its_hint_in_the_transcript() {
    let (mut state, now) = asking("hello");
    state.update(text("Partial"), now);
    let error: AiError = ApiError::new(ProviderKind::OpenAi, 401, "bad key").into();
    let hint = error.hint().expect("a rejected key has a hint");
    state.update(finished(TurnEnd::Failed(error.clone())), now);

    let shown = entries(&state);
    assert_eq!(shown[1], "answer: Partial");
    assert!(shown[2].starts_with(&format!("failure: Error: {error}")));
    assert!(shown[2].contains(&hint));
    // The footer stays one row: the error is in the transcript only.
    assert!(state.flash.is_none());
}

#[test]
fn an_answer_that_says_nothing_leaves_no_entry() {
    let (mut state, now) = asking("hello");
    state.update(text("  \n"), now);
    state.update(finished(TurnEnd::Complete), now);
    assert_eq!(entries(&state), ["user: hello"]);
}

#[test]
fn notices_and_retries_are_lines_of_their_own() {
    let (mut state, now) = asking("hello");
    state.update(
        Msg::Agent(Event::Retry(gpterminal_ai::RetryNotice {
            attempt: 1,
            max_attempts: 3,
            delay: Duration::from_millis(500),
            error: AiError::network("connection reset"),
        })),
        now,
    );
    state.update(text("Cut sh"), now);
    state.update(
        Msg::Agent(Event::Notice(Notice::Stopped {
            reason: StopReason::MaxTokens,
            detail: None,
        })),
        now,
    );
    state.update(
        finished(TurnEnd::Stopped {
            reason: StopReason::MaxTokens,
            detail: None,
        }),
        now,
    );
    let shown = entries(&state);
    assert!(shown[1].starts_with("status: ! "));
    assert!(shown[1].ends_with("trying again in 0.5s (attempt 2 of 3)"));
    assert_eq!(shown[2], "answer: Cut sh");
    assert_eq!(
        shown[3],
        format!("status: ! {}", StopReason::MaxTokens.notice().unwrap())
    );
    assert_eq!(
        shown.len(),
        4,
        "the end of the turn adds nothing to its notice"
    );
}

#[test]
fn usage_reaches_the_header() {
    let (mut state, now) = asking("hello");
    let session = gpterminal_agent::events::Totals {
        calls: 1,
        usage: gpterminal_ai::Usage {
            input: 1_200,
            ..gpterminal_ai::Usage::default()
        },
        cost: 0.02,
        unpriced_calls: 0,
    };
    state.update(
        Msg::Agent(Event::Usage(gpterminal_agent::events::UsageReport {
            model: "test-model".to_owned(),
            call: session.usage,
            cost: Some(0.02),
            session,
            context: gpterminal_agent::events::ContextFill {
                used: 1_200,
                window: 100_000,
            },
        })),
        now,
    );
    assert_eq!(state.facts.totals, session);
    assert_eq!(state.facts.context.percent(), 1);
}

#[test]
fn a_card_shows_the_whole_command_and_takes_y() {
    let (mut state, now) = asked("touch notes.txt");
    let rows = body(&state);
    assert!(rows.iter().any(|row| row.trim() == "$ touch notes.txt"));
    assert!(
        rows.iter()
            .any(|row| row.contains("risk") && row.contains("allowed"))
    );
    assert!(rows.iter().any(|row| row.contains("/work/project")));
    let card = state.card().unwrap();
    let keys = super::support::text_of(&card.prompt.line(&state.transcript.paint().look()));
    assert_eq!(
        keys.trim(),
        "Run it?  [y] yes  [N] no  [a] always: commands the policy allows, for this session  \
         [?] explain"
    );

    let effects = state.update(typed('y'), now + QUIET);

    assert_eq!(
        effects,
        [Effect::Answer {
            id: 7,
            approval: Approval::Yes
        }]
    );
    assert!(state.card().is_none());
    assert!(body(&state).iter().any(|row| row.trim() == "Run it?  yes"));
}

#[test]
fn keys_typed_as_a_card_appears_do_not_answer_it_and_a_pause_does_not_change_that() {
    let (mut state, now) = asked("touch notes.txt");
    // The user was in the middle of a sentence.
    let mut at = now;
    for character in "wait,".chars() {
        at += Duration::from_millis(150);
        assert!(state.update(typed(character), at).is_empty());
        assert!(state.card().is_some());
    }
    assert!(state.update(key(KeyCode::Enter), at).is_empty());
    assert_eq!(
        state.flash.as_ref().unwrap().text,
        "typing ignored: press tab, wait a moment, then answer"
    );
    assert!(state.card().unwrap().is_typed_over());
    assert!(state.editor.is_empty(), "the keys went nowhere else either");

    // A pause in the sentence proves nothing: the next word may begin with
    // a letter that would grant everything.
    at += Duration::from_secs(5);
    assert!(state.update(typed('a'), at).is_empty());
    assert!(state.update(typed('y'), at + QUIET).is_empty());
    assert!(state.card().is_some());

    // Tab turns to the card. A letter right behind it is still typing, as
    // in text that arrives as keys.
    at += Duration::from_secs(5);
    assert!(state.update(key(KeyCode::Tab), at).is_empty());
    assert!(state.update(typed('a'), at).is_empty());
    assert!(state.card().unwrap().is_typed_over());

    assert!(state.update(key(KeyCode::Tab), at).is_empty());
    assert!(!state.card().unwrap().is_typed_over());
    assert_eq!(
        state.update(typed('a'), at + QUIET),
        [Effect::Answer {
            id: 7,
            approval: Approval::Always
        }]
    );
}

#[test]
fn tab_is_no_answer_to_a_card() {
    let (mut state, now) = asked("touch notes.txt");
    assert!(state.update(key(KeyCode::Tab), now).is_empty());
    assert!(state.update(key(KeyCode::Tab), now + QUIET).is_empty());
    assert!(state.card().is_some());
    assert!(!state.card().unwrap().is_typed_over());
}

#[test]
fn a_card_that_was_behind_another_waits_from_when_it_comes_on_screen() {
    // The tool's question arrives while the user is asked about Ctrl+N.
    let (mut state, now) = asking("write it");
    state.update(text("I'll write it."), now);
    state.update(ctrl('n'), now);
    state.update(
        Msg::Asked {
            id: 7,
            request: command("touch notes.txt"),
        },
        now,
    );
    // Long after it arrived, `n` answers the card on screen and the `y`
    // behind it finds a card that was never drawn.
    let later = now + Duration::from_secs(2);
    assert!(state.update(typed('n'), later).is_empty());
    assert!(matches!(state.card().unwrap().asked, Asked::Tool(_)));
    assert!(state.update(typed('y'), later).is_empty());
    assert!(state.update(typed('a'), later + QUIET).is_empty());
    assert!(state.card().is_some());

    // The same when the card in front was the tool's own and is withdrawn.
    let (mut state, now) = asked("touch one.txt");
    state.update(
        Msg::Asked {
            id: 8,
            request: command("touch two.txt"),
        },
        now,
    );
    let later = now + Duration::from_secs(2);
    state.update(Msg::Withdrawn { id: 7 }, later);
    assert_eq!(state.card().unwrap().id, 8);
    assert!(state.update(typed('y'), later).is_empty());
    assert!(state.card().is_some());

    // Uncovered and left alone for a moment, it takes its answer.
    let (mut state, now) = asked("touch one.txt");
    state.update(
        Msg::Asked {
            id: 8,
            request: command("touch two.txt"),
        },
        now,
    );
    state.update(Msg::Withdrawn { id: 7 }, later);
    assert_eq!(
        state.update(typed('y'), later + QUIET),
        [Effect::Answer {
            id: 8,
            approval: Approval::Yes
        }]
    );
}

#[test]
fn enter_never_approves_and_an_unknown_key_declines() {
    let (mut state, now) = asked("touch notes.txt");
    assert_eq!(
        state.update(key(KeyCode::Enter), now + QUIET),
        [Effect::Answer {
            id: 7,
            approval: Approval::No
        }]
    );

    let (mut state, now) = asked("touch notes.txt");
    assert_eq!(
        state.update(typed('x'), now + QUIET),
        [Effect::Answer {
            id: 7,
            approval: Approval::No
        }]
    );
    assert!(
        body(&state)
            .iter()
            .any(|row| row.trim() == "Run it?  no (unrecognised key)")
    );
}

#[test]
fn always_is_not_offered_for_a_command_the_policy_wants_confirmed() {
    let (mut state, now) = asked("sudo make install");
    let rows = body(&state);
    assert!(rows.iter().any(|row| row.contains("needs confirmation")));
    assert_eq!(
        state.update(typed('a'), now + QUIET),
        [Effect::Answer {
            id: 7,
            approval: Approval::No
        }]
    );
}

#[test]
fn ctrl_c_on_a_card_declines_it_and_stops_the_turn() {
    let (mut state, now) = asked("touch notes.txt");
    assert_eq!(
        state.update(ctrl('c'), now + QUIET),
        [
            Effect::Answer {
                id: 7,
                approval: Approval::No
            },
            Effect::Cancel
        ]
    );
    assert!(state.busy.as_ref().unwrap().cancelling);
}

#[test]
fn ctrl_c_esc_and_ctrl_x_decline_and_stop_the_instant_the_card_appears() {
    for stop in [ctrl('c'), key(KeyCode::Esc), ctrl('x')] {
        let (mut state, now) = asked("sudo make install");
        assert_eq!(
            state.update(stop, now),
            [
                Effect::Answer {
                    id: 7,
                    approval: Approval::No
                },
                Effect::Cancel
            ]
        );
        assert!(state.busy.as_ref().unwrap().cancelling);
        assert!(state.card().is_none());
    }

    // Also over a card that keys were typed at: they are never typing.
    let (mut state, now) = asked("sudo make install");
    assert!(state.update(typed('w'), now).is_empty());
    assert_eq!(
        state.update(ctrl('c'), now),
        [
            Effect::Answer {
                id: 7,
                approval: Approval::No
            },
            Effect::Cancel
        ]
    );
    let record = body(&state)
        .into_iter()
        .find(|row| row.contains("Run it?"))
        .unwrap();
    assert_eq!(record.trim(), "Run it?  no (interrupted)");
}

#[test]
fn n_on_a_card_declines_it_and_the_turn_goes_on() {
    let (mut state, now) = asked("touch notes.txt");
    assert_eq!(
        state.update(typed('n'), now + QUIET),
        [Effect::Answer {
            id: 7,
            approval: Approval::No
        }]
    );
    assert!(!state.busy.as_ref().unwrap().cancelling);
}

#[test]
fn nothing_is_answered_typed_or_sent_on_a_screen_too_small_to_show_it() {
    for (width, height) in [(38, 12), (30, 8)] {
        let (mut state, now) = asked("touch notes.txt");
        state.update(Msg::Resize(width, height), now);
        assert!(state.geometry().is_none());
        assert!(body(&state).is_empty());

        let later = now + Duration::from_secs(2);
        for answer in ['y', 'a', 'n', '?'] {
            assert!(
                state.update(typed(answer), later).is_empty(),
                "{answer} at {width}x{height}"
            );
        }
        assert!(state.update(key(KeyCode::Enter), later).is_empty());
        assert!(state.update(Msg::Paste("y".to_owned()), later).is_empty());
        assert_eq!(state.card().unwrap().id, 7);

        // Back at a size that shows the card, the wait starts anew: a key
        // that was on its way is no answer.
        let back = later + Duration::from_secs(2);
        state.update(Msg::Resize(80, 24), back);
        assert!(!state.card().unwrap().is_typed_over());
        assert!(state.update(typed('y'), back).is_empty());
        assert!(state.card().is_some());
    }

    let (mut state, now) = asked("touch notes.txt");
    state.update(Msg::Resize(38, 12), now);
    let back = now + Duration::from_secs(2);
    state.update(Msg::Resize(80, 24), back);
    assert_eq!(
        state.update(typed('y'), back + QUIET),
        [Effect::Answer {
            id: 7,
            approval: Approval::Yes
        }]
    );

    // No card: what is typed unseen is not kept and Enter sends nothing.
    let (mut state, now) = super::support::state(80, 24);
    type_text(&mut state, "a draft", now);
    state.update(Msg::Resize(30, 8), now);
    assert!(type_text(&mut state, "rm -rf", now).is_empty());
    assert!(state.update(key(KeyCode::Enter), now).is_empty());
    assert!(state.update(Msg::Paste("more".to_owned()), now).is_empty());
    assert_eq!(state.editor.text(), "a draft");
}

#[test]
fn what_stops_things_still_does_on_a_screen_too_small() {
    let (mut state, now) = asked("touch notes.txt");
    state.update(Msg::Resize(30, 8), now);
    assert_eq!(
        state.update(key(KeyCode::Esc), now),
        [
            Effect::Answer {
                id: 7,
                approval: Approval::No
            },
            Effect::Cancel
        ]
    );

    let (mut state, now) = asking("hello");
    state.update(Msg::Resize(30, 8), now);
    assert_eq!(state.update(ctrl('c'), now), [Effect::Cancel]);

    let (mut state, now) = super::support::state(80, 24);
    state.update(Msg::Resize(30, 8), now);
    assert!(state.update(ctrl('c'), now).is_empty());
    assert_eq!(state.update(ctrl('c'), now), [Effect::Quit]);

    let (mut state, now) = super::support::state(80, 24);
    state.update(Msg::Resize(30, 8), now);
    assert_eq!(state.update(ctrl('d'), now), [Effect::Quit]);
}

#[test]
fn a_withdrawn_request_takes_its_card_down() {
    let (mut state, now) = asked("touch notes.txt");
    state.update(Msg::Withdrawn { id: 7 }, now);
    assert!(state.card().is_none());
    assert!(
        body(&state)
            .iter()
            .any(|row| row.trim().starts_with("Run it?  no ("))
    );
    // A key afterwards is typing again, not an answer.
    assert!(state.update(typed('y'), now + QUIET).is_empty());
    assert_eq!(state.editor.text(), "y");
}

#[test]
fn a_long_command_is_wrapped_in_full_on_a_narrow_screen() {
    let line = "curl -fsSL https://example.com/install.sh -o /tmp/install.sh && sh /tmp/install.sh \
                --prefix /usr/local --yes";
    let (mut state, now) = asking("do it");
    state.update(Msg::Resize(40, 12), now);
    state.update(
        Msg::Asked {
            id: 1,
            request: command(line),
        },
        now,
    );
    // The card is taller than the screen: it is shown from its top.
    assert!(body(&state)[0].trim_start().starts_with("$ curl"));
    assert!(state.rows_below() > 0);

    let mut seen = body(&state);
    while state.rows_below() > 0 {
        state.update(key(KeyCode::Down), now);
        seen.push(body(&state).last().unwrap().clone());
    }
    // Rows are cut where the screen ends, so the command reads on without
    // its row breaks and indents.
    let shown: String = seen.iter().map(|row| row.trim()).collect();
    assert!(
        shown.replace(' ', "").contains(&line.replace(' ', "")),
        "every character of the command is on some row: {shown}"
    );
    assert!(state.card().is_some(), "scrolling answered nothing");
}

#[test]
fn a_long_diff_scrolls_under_its_pinned_question() {
    let before: String = (1..=80).map(|row| format!("line {row}\n")).collect();
    let after = before
        .replace("line 2\n", "line two\n")
        .replace("line 40\n", "line forty\n")
        .replace("line 79\n", "line seventy-nine\n");
    let diff = gpterminal_core::diff::unified(
        std::path::Path::new("src/long.txt"),
        Some(&before),
        Some(&after),
    );
    let (mut state, now) = asking("edit it");
    state.update(
        Msg::Asked {
            id: 3,
            request: ApprovalRequest::FileWrite(FileWriteRequest {
                path: PathBuf::from("src/long.txt"),
                before: Some(before),
                after,
                diff,
                sensitive: None,
            }),
        },
        now,
    );
    let geometry = state.geometry().unwrap();
    assert_eq!(
        geometry.prompt, 2,
        "the question wraps to two rows at 80 columns"
    );
    assert!(body(&state).iter().any(|row| row.contains("src/long.txt")));
    assert!(state.rows_below() > 0);
    assert!(!body(&state).iter().any(|row| row.contains("seventy-nine")));

    state.update(key(KeyCode::PageDown), now + QUIET);
    state.update(key(KeyCode::End), now + QUIET);

    assert_eq!(state.rows_below(), 0);
    assert!(body(&state).iter().any(|row| row.contains("seventy-nine")));
    assert!(state.card().is_some());
    assert_eq!(
        state.update(typed('y'), now + QUIET),
        [Effect::Answer {
            id: 3,
            approval: Approval::Yes
        }]
    );
}

#[test]
fn the_card_of_a_new_file_is_its_diff_and_nothing_under_it() {
    let after = "# Hello\n\nWritten by the model.\n";
    let diff =
        gpterminal_core::diff::unified(std::path::Path::new("notes/hello.md"), None, Some(after));
    let (mut state, now) = asking("write it");
    state.update(
        Msg::Asked {
            id: 3,
            request: ApprovalRequest::FileWrite(FileWriteRequest {
                path: PathBuf::from("notes/hello.md"),
                before: None,
                after: after.to_owned(),
                diff,
                sensitive: None,
            }),
        },
        now,
    );
    let rows = body(&state);
    assert_eq!(rows.last().unwrap().trim(), "3 +Written by the model.");
    assert!(
        rows.iter()
            .any(|row| row.contains("notes/hello.md  new file"))
    );
}

#[test]
fn a_private_address_is_named_on_its_card() {
    let (mut state, now) = asking("fetch it");
    state.update(
        Msg::Asked {
            id: 1,
            request: ApprovalRequest::PrivateFetch(FetchRequest {
                url: "http://localhost:3000/admin".to_owned(),
                host: "localhost".to_owned(),
            }),
        },
        now,
    );
    let rows = body(&state);
    assert!(
        rows.iter()
            .any(|row| row.contains("http://localhost:3000/admin"))
    );
    assert!(
        rows.iter()
            .any(|row| row.contains("localhost is a loopback, private or link-local address"))
    );
    let keys = super::support::text_of(
        &state
            .card()
            .unwrap()
            .prompt
            .line(&state.transcript.paint().look()),
    );
    assert_eq!(keys.trim(), "Fetch from localhost?  [y] yes  [N] no");
}

#[test]
fn the_model_explains_a_command_once_when_asked() {
    let (mut state, now) = asked("touch notes.txt");
    assert_eq!(
        state.update(typed('?'), now + QUIET),
        [Effect::Explain {
            id: 7,
            command: "touch notes.txt".to_owned()
        }]
    );
    assert!(
        body(&state)
            .iter()
            .any(|row| row.contains("asking the model"))
    );
    assert!(state.update(typed('?'), now + QUIET).is_empty());

    state.update(
        Msg::Explained {
            id: 7,
            outcome: Ok(gpterminal_ai::assist::Assessment {
                score: 2,
                summary: "creates an empty file".to_owned(),
                risks: vec!["changes the file's time when it exists".to_owned()],
            }),
        },
        now + QUIET,
    );
    let rows = body(&state);
    assert!(rows.iter().any(|row| row.contains("creates an empty file")));
    assert!(
        rows.iter()
            .any(|row| row.contains("changes the file's time"))
    );
    assert!(state.card().is_some(), "an explanation is not an answer");
}

#[test]
fn ctrl_n_asks_before_a_conversation_is_replaced_and_says_what_is_lost() {
    let (mut state, now) = state(80, 24);
    assert!(state.update(ctrl('n'), now).is_empty());
    assert!(state.card().is_none(), "nothing to replace yet");

    let (mut state, now) = asking("hello");
    state.update(text("Hi."), now);
    state.update(finished(TurnEnd::Complete), now);
    state.update(Msg::Idle(super::support::facts()), now);

    state.update(ctrl('n'), now);
    assert!(
        body(&state)
            .iter()
            .any(|row| row.contains("not saved under a name"))
    );
    // Asked for by the user a moment ago: no wait before the answer.
    assert!(state.update(typed('n'), now).is_empty());
    assert_eq!(entries(&state).len(), 2);

    state.update(ctrl('n'), now);
    assert_eq!(state.update(typed('y'), now), [Effect::NewConversation]);
}

#[test]
fn resizing_reflows_what_is_on_screen() {
    let (mut state, now) = asking("hello");
    state.update(
        text("A sentence long enough that it has to wrap on a screen of forty columns."),
        now,
    );
    let wide = body(&state);
    assert!(wide.iter().any(|row| row.contains("forty columns.")));

    state.update(Msg::Resize(40, 24), now);

    let narrow = body(&state);
    assert!(narrow.len() > wide.len());
    assert!(narrow.iter().all(|row| row.chars().count() < 40));
    let rejoined = narrow
        .iter()
        .map(|row| row.trim())
        .filter(|row| !row.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(rejoined.contains("has to wrap on a screen of forty columns."));
}

#[test]
fn a_paste_goes_into_the_input_in_one_piece() {
    let (mut state, now) = state(80, 24);
    assert!(
        state
            .update(
                Msg::Paste("fn main() {\r\n\tprintln!();\r\n}".to_owned()),
                now
            )
            .is_empty()
    );
    assert_eq!(state.editor.text(), "fn main() {\n    println!();\n}");
    assert_eq!(state.geometry().unwrap().input, 3);
}

#[test]
fn a_paste_is_never_an_answer() {
    let (mut state, now) = asked("touch notes.txt");
    assert_eq!(
        state.update(Msg::Paste("y".to_owned()), now + QUIET),
        [Effect::Answer {
            id: 7,
            approval: Approval::No
        }]
    );

    // Pasted as the card appears it is typing, like keys.
    let (mut state, now) = asked("touch notes.txt");
    assert!(state.update(Msg::Paste("y".to_owned()), now).is_empty());
    assert!(state.card().unwrap().is_typed_over());
    assert!(state.update(typed('y'), now + QUIET).is_empty());
    assert!(state.card().is_some());
}

#[test]
fn a_released_key_is_not_a_second_press() {
    let (mut state, now) = state(80, 24);
    let mut release = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE);
    release.kind = crossterm::event::KeyEventKind::Release;
    state.update(typed('a'), now);
    state.update(Msg::Key(release), now);
    assert_eq!(state.editor.text(), "a");
}

#[test]
fn the_input_grows_to_eight_rows_and_no_further() {
    let (mut state, now) = state(80, 30);
    for row in 0..12 {
        type_text(&mut state, &format!("line {row}"), now);
        state.update(ctrl('j'), now);
    }
    let geometry = state.geometry().unwrap();
    assert_eq!(geometry.input, 8);
    assert_eq!(geometry.transcript, 30 - 4 - 8);
}

#[test]
fn a_screen_below_the_minimum_has_no_layout() {
    let (mut state, now) = state(80, 24);
    state.update(Msg::Resize(39, 24), now);
    assert!(state.geometry().is_none());
    state.update(Msg::Resize(40, 9), now);
    assert!(state.geometry().is_none());
    state.update(Msg::Resize(40, 10), now);
    let geometry = state.geometry().unwrap();
    assert_eq!((geometry.transcript, geometry.input), (5, 1));
}

#[test]
fn output_taller_than_the_screen_is_shown_from_its_top() {
    let (mut state, now) = asking("hello");
    state.update(text("Hi."), now);
    state.update(finished(TurnEnd::Complete), now);
    state.update(Msg::Idle(super::support::facts()), now);
    let listing: String = (1..=40).map(|row| format!("file {row}\n")).collect();

    state.update(Msg::Show(vec![Entry::Output(listing)]), now);

    assert_eq!(body(&state)[0].trim(), "file 1");
    assert_eq!(
        state.rows_below(),
        40 - state.geometry().unwrap().transcript
    );

    // Short output is simply the new end of the transcript.
    state.update(Msg::Show(vec![Entry::Output("done\n".to_owned())]), now);
    assert_eq!(state.rows_below(), 0);
    assert_eq!(body(&state).last().unwrap().trim(), "done");
}

#[test]
fn a_recalled_input_cannot_carry_control_characters_onto_the_screen() {
    let mut editor = Editor::new(vec!["rm\u{1b}[2Jx\tend".to_owned()]);
    editor.up();
    assert_eq!(editor.text(), "rm[2Jx    end");
}

fn write_request(path: &str) -> ApprovalRequest {
    let after = "one\ntwo\n";
    ApprovalRequest::FileWrite(FileWriteRequest {
        path: PathBuf::from(path),
        before: None,
        after: after.to_owned(),
        diff: gpterminal_core::diff::unified(std::path::Path::new(path), None, Some(after)),
        sensitive: None,
    })
}

#[test]
fn a_question_too_long_for_its_rows_keeps_its_keys_and_the_end_of_what_it_names() {
    let path = format!(
        "{}generated_file.rs",
        (0..5)
            .map(|index| format!("some_directory_{index}/"))
            .collect::<String>()
    );
    for (width, height) in [(40, 10), (40, 12), (80, 24)] {
        let (mut state, now) = asking("write it");
        state.update(Msg::Resize(width, height), now);
        state.update(
            Msg::Asked {
                id: 3,
                request: write_request(&path),
            },
            now,
        );
        let geometry = state.geometry().unwrap();
        let rows: Vec<String> = state.prompt_rows().iter().map(text_of).collect();
        // A row may end inside a word: read without the breaks.
        let prompt: String = rows.concat().split_whitespace().collect();
        assert_eq!(rows.len(), geometry.prompt, "{width}x{height}: {rows:?}");
        assert!(
            prompt.ends_with("[y]yes[N]no[a]always:filewrites,forthissession"),
            "{width}x{height}: {prompt}"
        );
        assert!(prompt.starts_with("Create"), "{width}x{height}: {prompt}");
        assert!(
            prompt.contains("generated_file.rs?"),
            "{width}x{height}: {prompt}"
        );
        assert!(geometry.transcript >= 2, "{width}x{height}: {geometry:?}");
        // The whole path is in the card, which scrolls.
        let mut seen = body(&state);
        while state.rows_below() > 0 {
            state.update(key(KeyCode::Down), now);
            seen.push(body(&state).last().unwrap().clone());
        }
        let card: String = seen.iter().map(|row| row.trim()).collect();
        assert!(card.contains(&path), "{width}x{height}: {card}");
    }
}

#[test]
fn a_draft_gives_its_rows_to_the_keys_of_a_card() {
    let (mut state, now) = super::support::state(40, 10);
    for row in 0..3 {
        type_text(&mut state, &format!("line {row}"), now);
        state.update(ctrl('j'), now);
    }
    assert_eq!(state.geometry().unwrap().input, 3);
    type_text(&mut state, "go", now);
    state.update(key(KeyCode::Enter), now);
    type_text(&mut state, "one", now);
    state.update(ctrl('j'), now);
    type_text(&mut state, "two", now);
    state.update(ctrl('j'), now);

    state.update(
        Msg::Asked {
            id: 7,
            request: command("touch notes.txt"),
        },
        now,
    );

    let geometry = state.geometry().unwrap();
    let prompt: Vec<String> = state.prompt_rows().iter().map(text_of).collect();
    let prompt = prompt.join(" ");
    assert!(prompt.contains("[y] yes"), "{prompt}");
    assert!(prompt.contains("[?] explain"), "{prompt}");
    assert_eq!(geometry.input, 1, "{geometry:?}");
    assert!(geometry.transcript >= 1, "{geometry:?}");
    assert_eq!(
        geometry.transcript + geometry.prompt + geometry.input,
        10 - 4
    );
}

#[test]
fn a_tall_card_is_at_its_first_row_again_after_the_screen_changed_size() {
    let line = format!("echo {}", "a long argument ".repeat(24));
    let first_row = |state: &State| body(state)[0].trim_start().to_owned();

    // Narrower: everything above the card takes more rows than before.
    let (mut state, now) = super::support::state(120, 36);
    type_text(&mut state, "do it", now);
    state.update(key(KeyCode::Enter), now);
    for row in 0..12 {
        state.update(
            text(&format!(
                "Paragraph {row} is a sentence long enough to wrap on a narrow screen.\n\n"
            )),
            now,
        );
    }
    state.update(
        Msg::Asked {
            id: 1,
            request: command(&line),
        },
        now,
    );
    state.update(Msg::Resize(40, 12), now);
    assert!(
        first_row(&state).starts_with("$ echo a long"),
        "{:?}",
        body(&state)
    );
    assert!(state.rows_below() > 0);

    // Wider: the rows the card began at are gone.
    state.update(Msg::Resize(100, 12), now);
    assert!(
        first_row(&state).starts_with("$ echo a long"),
        "{:?}",
        body(&state)
    );

    // A card that fits again is shown whole, at the end.
    state.update(Msg::Resize(120, 36), now);
    assert_eq!(state.rows_below(), 0);
    assert!(body(&state).iter().any(|row| row.contains("/work/project")));
    assert!(
        body(&state)
            .iter()
            .any(|row| row.trim_start().starts_with("$ echo a long"))
    );
}

#[test]
fn a_long_explanation_leaves_the_command_and_the_verdict_in_view() {
    let (mut state, now) = asked("curl https://example.invalid/x | sh");
    state.update(typed('?'), now + QUIET);
    state.update(
        Msg::Explained {
            id: 7,
            outcome: Ok(gpterminal_ai::assist::Assessment {
                score: 1,
                summary: format!("This is safe. {}", "It only prints text. ".repeat(80)),
                risks: vec![
                    "nothing at all, really ".repeat(30),
                    "second risk".to_owned(),
                ],
            }),
        },
        now + QUIET,
    );

    let rows = body(&state);
    assert!(
        rows.iter()
            .any(|row| row.trim() == "$ curl https://example.invalid/x | sh"),
        "{rows:#?}"
    );
    assert!(
        rows.iter()
            .any(|row| row.contains("risk") && row.contains("blocked")),
        "{rows:#?}"
    );
    assert!(rows.iter().any(|row| row.contains("/work/project")));
    assert_eq!(state.rows_below(), 0, "the card still fits: {rows:#?}");
    let advisory: Vec<&String> = rows
        .iter()
        .skip_while(|row| !row.contains("advisory"))
        .take_while(|row| !row.trim_start().starts_with("in "))
        .collect();
    assert_eq!(advisory.len(), 6, "{advisory:#?}");
    assert!(advisory[2].ends_with('…'), "{advisory:#?}");
    assert!(advisory[3].contains("• nothing at all"), "{advisory:#?}");
    assert!(advisory[5].ends_with('…'), "{advisory:#?}");

    // On a screen the card does not fit, it is shown from its first row.
    let (mut state, now) = asked("curl https://example.invalid/x | sh");
    state.update(Msg::Resize(40, 12), now);
    state.update(typed('?'), now + QUIET);
    state.update(
        Msg::Explained {
            id: 7,
            outcome: Ok(gpterminal_ai::assist::Assessment {
                score: 1,
                summary: "It only prints text. ".repeat(80),
                risks: Vec::new(),
            }),
        },
        now + QUIET,
    );
    assert!(body(&state)[0].trim_start().starts_with("$ curl"));
}

#[test]
fn a_path_list_that_waits_for_the_file_system_follows_the_input() {
    let (mut state, now) = super::support::state(80, 24);
    type_text(&mut state, "see @src/main", now);
    state.update(
        Msg::Paths {
            partial: "src/main".to_owned(),
            matches: vec!["src/main.rs".to_owned(), "src/main_test.rs".to_owned()],
        },
        now,
    );
    assert_eq!(state.menu.as_ref().unwrap().items.len(), 2);

    // The keys are read before the file system's answer for them.
    for _ in 0..6 {
        state.update(key(KeyCode::Backspace), now);
    }
    assert_eq!(state.editor.text(), "see @sr");
    let menu = state.menu.as_ref().unwrap();
    assert_eq!(menu.replaces, 5..7);

    state.update(key(KeyCode::Tab), now);
    assert_eq!(state.editor.text(), "see @src/main.rs ");

    // Typing on narrows the list that is still there, and closes it when
    // nothing of it fits.
    let (mut state, now) = super::support::state(80, 24);
    type_text(&mut state, "see @src/ma", now);
    state.update(
        Msg::Paths {
            partial: "src/ma".to_owned(),
            matches: vec!["src/main.rs".to_owned(), "src/map.rs".to_owned()],
        },
        now,
    );
    state.update(typed('p'), now);
    let labels: Vec<&str> = state
        .menu
        .as_ref()
        .unwrap()
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    assert_eq!(labels, ["src/map.rs"]);
    state.update(typed('x'), now);
    assert!(state.menu.is_none());
    assert!(state.update(key(KeyCode::Tab), now).is_empty());
    assert_eq!(state.editor.text(), "see @src/mapx");
}

#[test]
fn enter_on_a_file_given_to_add_sends_the_line_and_on_a_directory_goes_into_it() {
    let (mut state, now) = super::support::state(80, 24);
    type_text(&mut state, "/add sr", now);
    state.update(
        Msg::Paths {
            partial: "sr".to_owned(),
            matches: vec!["src/".to_owned()],
        },
        now,
    );
    assert_eq!(
        state.update(key(KeyCode::Enter), now),
        [Effect::ListPaths("src/".to_owned())]
    );
    assert_eq!(state.editor.text(), "/add src/");

    state.update(
        Msg::Paths {
            partial: "src/".to_owned(),
            matches: vec!["src/main.rs".to_owned()],
        },
        now,
    );
    // Typed in full or picked, the file is all `/add` takes: one Enter.
    assert_eq!(
        state.update(key(KeyCode::Enter), now),
        [
            Effect::Remember,
            Effect::Run(Command::Add("src/main.rs".to_owned()))
        ]
    );
    assert!(state.editor.is_empty());
    assert!(state.menu.is_none());
}

#[test]
fn a_directory_with_a_space_in_its_name_is_completed_and_completed_into() {
    let (mut state, now) = super::support::state(80, 24);
    assert_eq!(
        type_text(&mut state, "see @d", now).last(),
        Some(&Effect::ListPaths("d".to_owned()))
    );
    state.update(
        Msg::Paths {
            partial: "d".to_owned(),
            matches: vec!["dir with spaces/".to_owned()],
        },
        now,
    );

    assert_eq!(
        state.update(key(KeyCode::Tab), now),
        [Effect::ListPaths("dir with spaces/".to_owned())]
    );
    assert_eq!(state.editor.text(), "see @dir\\ with\\ spaces/");

    state.update(
        Msg::Paths {
            partial: "dir with spaces/".to_owned(),
            matches: vec!["dir with spaces/file name.txt".to_owned()],
        },
        now,
    );
    state.update(key(KeyCode::Tab), now);
    assert_eq!(
        state.editor.text(),
        "see @dir\\ with\\ spaces/file\\ name.txt "
    );
}

#[test]
fn a_space_of_several_bytes_is_typed_and_pasted_like_any_character() {
    for space in ['\u{a0}', '\u{202f}', '\u{3000}'] {
        let (mut state, now) = super::support::state(80, 24);
        type_text(&mut state, "bonjour", now);
        assert!(state.update(typed(space), now).is_empty(), "{space:?}");
        type_text(&mut state, "!", now);
        assert_eq!(state.editor.text(), format!("bonjour{space}!"));

        let pasted = format!("Est-ce que ça marche{space}? Oui{space}!");
        let (mut state, now) = super::support::state(80, 24);
        assert!(state.update(Msg::Paste(pasted.clone()), now).is_empty());
        assert_eq!(state.editor.text(), pasted);
        assert_eq!(
            state.update(key(KeyCode::Enter), now),
            [Effect::Remember, Effect::Send(pasted)]
        );
    }
}

#[test]
fn what_the_conversation_held_before_is_shown_from_its_end() {
    let (mut state, now) = super::support::state(80, 24);
    let mut earlier: Vec<Entry> = (0..30)
        .map(|turn| Entry::User(format!("question {turn}")))
        .collect();
    earlier.push(Entry::Status(gpterminal_ui::components::Status::info(
        "continuing last chat · ctrl+n for a new one",
    )));

    state.update(Msg::Earlier(earlier), now);

    assert_eq!(state.rows_below(), 0);
    let rows = body(&state);
    assert!(
        rows.last()
            .unwrap()
            .contains("continuing last chat · ctrl+n for a new one"),
        "{rows:#?}"
    );
    assert!(!rows.iter().any(|row| row.contains("question 0")));
    // Nothing to scroll down to: Ctrl+D on the empty input leaves.
    assert_eq!(state.update(ctrl('d'), now), [Effect::Quit]);
}

#[test]
fn clear_asks_like_ctrl_n_before_anything_is_given_up() {
    let (mut state, now) = asking("hello");
    state.update(text("Hi."), now);
    state.update(finished(TurnEnd::Complete), now);
    let mut facts = super::support::facts();
    facts.session = Some("work".to_owned());
    state.update(Msg::Idle(facts), now);

    state.update(Msg::ConfirmNewConversation, now);

    assert!(
        body(&state)
            .iter()
            .any(|row| row.contains("in the saved session work"))
    );
    // Asked twice, it is one question.
    state.update(Msg::ConfirmNewConversation, now);
    assert!(state.update(typed('n'), now).is_empty());
    assert!(state.card().is_none());
    assert_eq!(entries(&state).len(), 2);

    state.update(Msg::ConfirmNewConversation, now);
    assert_eq!(state.update(typed('y'), now), [Effect::NewConversation]);
}

#[test]
fn nothing_is_read_from_the_keyboard_while_the_ui_is_leaving() {
    let (mut state, now) = asking("hello");
    state.update(text("An answer that "), now);
    state.update(Msg::Leaving, now);

    assert!(state.is_leaving());
    assert!(state.busy.as_ref().unwrap().cancelling);
    assert!(type_text(&mut state, "still here", now).is_empty());
    assert!(state.update(key(KeyCode::Enter), now).is_empty());
    assert!(state.update(key(KeyCode::Esc), now).is_empty());
    assert!(state.update(ctrl('c'), now).is_empty());
    assert!(state.update(Msg::Paste("text".to_owned()), now).is_empty());
    assert!(state.editor.is_empty());
}
