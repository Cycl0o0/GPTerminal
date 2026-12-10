use std::io;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use gpterminal_core::Failure;
use gpterminal_core::settings::ThemeMode;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::*;
use crate::layout;
use crate::style::ColorLevel;
use crate::term::Capture;
use crate::term::tests::{pipe, rendered, screens, terminal};

fn look(color: ColorLevel, glyphs: &'static Glyphs, width: usize) -> Look {
    Look::sized(Theme::new(ThemeMode::Auto, color), glyphs, width)
}

fn plain(width: usize) -> Look {
    look(ColorLevel::None, &Glyphs::UNICODE, width)
}

fn colour(width: usize) -> Look {
    look(ColorLevel::Ansi16, &Glyphs::UNICODE, width)
}

fn text_of(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

fn rows(lines: &[Line<'_>]) -> Vec<String> {
    lines.iter().map(text_of).collect()
}

fn shown(component: &dyn Render, look: &Look) -> Vec<String> {
    rows(&component.render(look).lines)
}

fn span_style(line: &Line<'_>, content: &str) -> Style {
    line.spans
        .iter()
        .find(|span| span.content == content)
        .unwrap_or_else(|| panic!("no span {content:?} in {line:?}"))
        .style
}

fn keyed(columns: u16, keys: impl IntoIterator<Item = KeyEvent>) -> Capture {
    Capture::with_keys(pipe(), terminal(columns), keys)
}

fn key(code: KeyCode) -> KeyEvent {
    code.into()
}

fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

fn typed(text: &str) -> Vec<KeyEvent> {
    text.chars().map(|c| key(KeyCode::Char(c))).collect()
}

fn keys(parts: impl IntoIterator<Item = Vec<KeyEvent>>) -> Vec<KeyEvent> {
    parts.into_iter().flatten().collect()
}

fn bold() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}

fn dim() -> Style {
    Style::new().add_modifier(Modifier::DIM)
}

#[test]
fn a_look_takes_its_width_from_a_terminal_and_none_from_a_pipe() {
    let on_terminal = Look::new(&terminal(72), ThemeMode::Auto);
    assert_eq!(on_terminal.width(), 72);
    assert_eq!(on_terminal.glyphs.success, "✓");
    assert_eq!(Look::new(&pipe(), ThemeMode::Auto).width(), usize::MAX);
    let ascii = Caps::new(ColorLevel::Ansi16, false, Some(80), true);
    let look = Look::new(&ascii, ThemeMode::Light);
    assert_eq!(look.glyphs.success, "ok");
    assert_eq!(look.style(Role::Accent), Style::new().fg(Color::Cyan));
    assert_eq!(
        look.style(Role::Dim),
        Style::new().add_modifier(Modifier::ITALIC)
    );
}

#[test]
fn sentences_wrap_at_100_columns_on_a_wide_terminal_and_never_in_a_pipe() {
    let words = "word ".repeat(50);
    let block = ErrorBlock::new(words.trim_end());
    let on_wide_terminal = shown(&block, &Look::new(&terminal(240), ThemeMode::Auto));
    assert_eq!(on_wide_terminal.len(), 3);
    assert!(on_wide_terminal.iter().all(|row| row.width() <= 100));
    let status = Status::caution(words.trim_end());
    assert_eq!(shown(&status, &plain(240)).len(), 3);

    let in_a_pipe = Look::new(&pipe(), ThemeMode::Auto);
    assert_eq!(shown(&block, &in_a_pipe).len(), 1);
    assert_eq!(shown(&status, &in_a_pipe).len(), 1);

    // A table is not prose: it uses the width it has.
    let mut table = Table::new(["text"]);
    table.row([words.trim_end().to_owned()]);
    assert_eq!(shown(&table, &plain(240))[1].width(), 240);
}

#[test]
fn a_status_line_is_a_glyph_and_a_message() {
    let wide = plain(80);
    assert_eq!(
        shown(&Status::success("saved 3 files"), &wide),
        ["✓ saved 3 files"]
    );
    assert_eq!(
        shown(&Status::caution("config file missing"), &wide),
        ["! config file missing"]
    );
    assert_eq!(
        shown(&Status::failure("build failed"), &wide),
        ["✗ build failed"]
    );
    assert_eq!(shown(&Status::info("3 sessions"), &wide), ["· 3 sessions"]);
}

#[test]
fn a_status_line_says_its_kind_without_colour_or_unicode() {
    let ascii = look(ColorLevel::None, &Glyphs::ASCII, 80);
    assert_eq!(shown(&Status::success("saved"), &ascii), ["ok saved"]);
    assert_eq!(
        shown(&Status::failure("build failed"), &ascii),
        ["x build failed"]
    );
    assert_eq!(
        shown(&Status::caution("no config"), &ascii),
        ["! no config"]
    );
    assert_eq!(shown(&Status::info("a note"), &ascii), ["- a note"]);
}

#[test]
fn a_status_line_colours_the_glyph_only() {
    let line = &Status::failure("build failed").render(&colour(80)).lines[0];
    assert_eq!(span_style(line, "✗"), Style::new().fg(Color::Red));
    assert_eq!(span_style(line, "build failed"), Style::new());
    let line = &Status::success("saved").render(&colour(80)).lines[0];
    assert_eq!(span_style(line, "✓"), Style::new().fg(Color::Green));
    let line = &Status::caution("careful").render(&colour(80)).lines[0];
    assert_eq!(span_style(line, "!"), Style::new().fg(Color::Yellow));
    let line = &Status::info("a note").render(&colour(80)).lines[0];
    assert_eq!(span_style(line, "a note"), dim());
}

#[test]
fn a_long_status_line_wraps_under_its_message() {
    let status = Status::caution("the config file has permissions that let others read it");
    assert_eq!(
        shown(&status, &plain(30)),
        [
            "! the config file has",
            "  permissions that let others",
            "  read it"
        ]
    );
}

#[test]
fn an_error_block_shows_message_causes_and_hint() {
    let failure = Failure::new("cannot reach http://127.0.0.1:9/v1")
        .with_source(io::Error::other("connection refused"))
        .with_hint("check the base URL with `gpterminal config show`");
    assert_eq!(
        shown(&ErrorBlock::from(&failure), &plain(100)),
        [
            "Error: cannot reach http://127.0.0.1:9/v1",
            "  cause: connection refused",
            "  hint: check the base URL with `gpterminal config show`",
        ]
    );
    assert_eq!(
        shown(&ErrorBlock::new("no session named nope"), &plain(100)),
        ["Error: no session named nope"]
    );
}

#[test]
fn an_error_block_shows_at_most_two_causes() {
    let block = ErrorBlock::new("request failed")
        .cause("the stream ended early")
        .cause("connection reset by peer")
        .cause("os error 54")
        .hint("try again");
    assert_eq!(
        shown(&block, &plain(100)),
        [
            "Error: request failed",
            "  cause: the stream ended early",
            "  cause: connection reset by peer",
            "  hint: try again",
        ]
    );
}

#[test]
fn an_error_block_is_red_and_bold_with_dim_labels() {
    let block = ErrorBlock::new("build failed")
        .cause("exit status 2")
        .hint("run it again");
    let lines = block.render(&colour(80)).lines;
    assert_eq!(
        span_style(&lines[0], "Error:"),
        Style::new().fg(Color::Red).add_modifier(Modifier::BOLD)
    );
    assert_eq!(span_style(&lines[0], "build failed"), Style::new());
    assert_eq!(span_style(&lines[1], "cause:"), dim());
    assert_eq!(span_style(&lines[2], "hint:"), dim());
    // Without colour the label is still set apart.
    let lines = block.render(&plain(80)).lines;
    assert_eq!(span_style(&lines[0], "Error:"), bold());
}

#[test]
fn an_error_block_keeps_the_lines_of_a_message_and_wraps_long_ones() {
    let block = ErrorBlock::new("the server rejected the request\nmodel not found: gpt-9")
        .hint("list the models with `gpterminal config models`");
    assert_eq!(
        shown(&block, &plain(36)),
        [
            "Error: the server rejected the",
            "  request",
            "  model not found: gpt-9",
            "  hint: list the models with",
            "    `gpterminal config models`",
        ]
    );
    assert_eq!(
        shown(&ErrorBlock::new("  \n"), &plain(80)),
        ["Error: unknown error"]
    );
}

#[test]
fn a_command_card_states_the_policy_decision_in_words() {
    let card = CommandCard::new("sudo apt install neovim").policy(
        Policy::NeedsConfirmation,
        ["uses sudo", "installs packages"],
    );
    assert_eq!(
        shown(&card, &plain(80)),
        [
            "  $ sudo apt install neovim",
            "  risk  needs confirmation: uses sudo; installs packages",
        ]
    );
    let words =
        |policy| shown(&CommandCard::new("x").policy(policy, [""; 0]), &plain(80))[1].clone();
    assert_eq!(words(Policy::Allowed), "  risk  allowed");
    assert_eq!(words(Policy::ReadOnly), "  risk  allowed, read-only");
    assert_eq!(words(Policy::Blocked), "  risk  blocked");
    assert_eq!(shown(&CommandCard::new("ls"), &plain(80)), ["  $ ls"]);
}

#[test]
fn a_command_card_colours_only_decisions_that_stop_the_command() {
    let line = |policy| {
        CommandCard::new("x")
            .policy(policy, ["because"])
            .render(&colour(80))
            .lines
            .remove(1)
    };
    assert_eq!(
        span_style(&line(Policy::NeedsConfirmation), "needs confirmation"),
        Style::new().fg(Color::Yellow)
    );
    assert_eq!(
        span_style(&line(Policy::Blocked), "blocked"),
        Style::new().fg(Color::Red)
    );
    assert_eq!(span_style(&line(Policy::Allowed), "allowed"), Style::new());
    let card = CommandCard::new("ls -la").render(&colour(80));
    assert_eq!(span_style(&card.lines[0], "$ "), dim());
    assert_eq!(span_style(&card.lines[0], "ls -la"), bold());
}

#[test]
fn a_model_opinion_is_labelled_advisory_and_follows_the_policy_line() {
    let card = CommandCard::new("rm -rf build")
        .advisory(4, "moderate", "deletes the build directory")
        .policy(Policy::NeedsConfirmation, ["recursive delete"]);
    let lines = card.render(&colour(80)).lines;
    assert_eq!(
        rows(&lines),
        [
            "  $ rm -rf build",
            "  risk  needs confirmation: recursive delete",
            "  advisory  4/10 moderate · deletes the build directory",
        ]
    );
    assert!(
        lines[2]
            .spans
            .iter()
            .skip(1)
            .all(|span| span.style == dim())
    );
    // On its own it still cannot pass for the policy's decision.
    let alone = CommandCard::new("ls").advisory(99, "low", "");
    assert_eq!(
        shown(&alone, &plain(80)),
        ["  $ ls", "  advisory  10/10 low"]
    );
}

#[test]
fn a_command_is_shown_whole_however_long() {
    let script = "for f in *.log; do\n  gzip \"$f\"\ndone";
    assert_eq!(
        shown(&CommandCard::new(script), &plain(80)),
        ["  $ for f in *.log; do", "      gzip \"$f\"", "    done"]
    );

    let long =
        "curl -sS https://example.com/install.sh --output /tmp/install.sh && sh /tmp/install.sh";
    let lines = shown(&CommandCard::new(long), &plain(30));
    assert!(lines.iter().all(|line| line.width() <= 30));
    let rejoined: String = lines.iter().map(|line| &line[4..]).collect();
    assert_eq!(rejoined, long);
}

#[test]
fn a_command_cannot_disguise_itself_with_control_characters() {
    let capture = Capture::new(pipe(), Caps::new(ColorLevel::Ansi16, true, Some(80), true));
    // Erases the line and writes a harmless command over the real one.
    let forged = "rm -rf ~ \x1b[2K\r  $ ls";
    capture
        .term()
        .err()
        .show(&CommandCard::new(forged).policy(Policy::Blocked, ["rm targeting home"]))
        .unwrap();
    let written = capture.err();
    assert!(written.contains("rm -rf ~ \\u{1b}[2K\\r  $ ls"));
    assert!(!written.contains("\x1b[2K"));
    assert!(!written.contains('\r'));
}

const ESCAPES_NOTE: &str =
    "  note  control characters are shown as escapes, each backslash as \\\\";

#[test]
fn a_real_tab_and_a_typed_backslash_t_make_different_cards() {
    let typed_out = CommandCard::new("printf 'a\\tb' | rm\\t-rf\\t~");
    assert_eq!(
        shown(&typed_out, &plain(80)),
        ["  $ printf 'a\\tb' | rm\\t-rf\\t~"]
    );
    // With real tabs this is `rm -rf ~`.
    let real = CommandCard::new("printf 'a\tb' | rm\t-rf\t~");
    assert_eq!(
        shown(&real, &plain(80)),
        ["  $ printf 'a\\tb' | rm\\t-rf\\t~", ESCAPES_NOTE]
    );

    // Both in one command: the typed backslash is the doubled one.
    let both = CommandCard::new("printf '\t\\t'").policy(Policy::Allowed, [""; 0]);
    assert_eq!(
        shown(&both, &plain(80)),
        ["  $ printf '\\t\\\\t'", ESCAPES_NOTE, "  risk  allowed"]
    );
    let swapped = CommandCard::new("printf '\\t\t'");
    assert_eq!(shown(&swapped, &plain(80))[0], "  $ printf '\\\\t\\t'");
}

#[test]
fn a_command_card_always_has_its_command_row() {
    let empty = CommandCard::new("").policy(Policy::NeedsConfirmation, ["empty command"]);
    assert_eq!(
        shown(&empty, &plain(80)),
        ["  $ ", "  risk  needs confirmation: empty command"]
    );
    assert_eq!(shown(&CommandCard::new("ls\n"), &plain(80)), ["  $ ls"]);
    assert_eq!(
        shown(&CommandCard::new("\n\nls"), &plain(80)),
        ["  $ ", "    ", "    ls"]
    );
    // A shell takes the carriage return of a CRLF ending as part of the
    // command, so the card shows it.
    assert_eq!(
        shown(&CommandCard::new("ls\r\npwd"), &plain(80)),
        ["  $ ls\\r", "    pwd", ESCAPES_NOTE]
    );
}

fn run_it() -> ChoicePrompt {
    ChoicePrompt::new("Run it?")
}

fn answer(prompt: &ChoicePrompt, keys: impl IntoIterator<Item = KeyEvent>) -> (Answer, Capture) {
    let capture = keyed(80, keys);
    let answer = prompt.ask(capture.term());
    (answer, capture)
}

fn last_row(capture: &Capture) -> String {
    let screen = rendered(&capture.err());
    screen[screen.len() - 2].clone()
}

#[test]
fn one_key_answers_a_prompt_and_leaves_a_one_line_record() {
    let (answer, capture) = answer(&run_it(), typed("y"));
    assert_eq!(
        answer,
        Answer {
            choice: Choice::Yes,
            reason: Reason::Pressed
        }
    );
    assert!(answer.is_yes());
    // The prompt is gone; only the record is left, on a line of its own.
    assert_eq!(rendered(&capture.err()), ["  Run it?  yes", ""]);
    assert_eq!(capture.out(), "");

    let (answer, capture) = answer_for("n");
    assert_eq!(answer.choice, Choice::No);
    assert_eq!(answer.reason, Reason::Pressed);
    assert_eq!(last_row(&capture), "  Run it?  no");
}

fn answer_for(text: &str) -> (Answer, Capture) {
    answer(&run_it(), typed(text))
}

#[test]
fn the_prompt_shows_its_keys_in_one_order_with_the_default_capitalised() {
    let prompt = run_it()
        .option(Choice::Explain)
        .option(Choice::Diff)
        .option_labelled(Choice::Always, "always for git status this session")
        .option(Choice::Edit);
    let capture = keyed(120, typed("n"));
    prompt.ask(capture.term());
    assert_eq!(
        screens(&capture.err())[0],
        [
            "  Run it?  [y] yes  [N] no  [e] edit  [a] always for git status this session  [d] diff  [?] explain"
        ]
    );

    let (_, capture) = answer(&run_it().default_yes(), typed("n"));
    assert_eq!(screens(&capture.err())[0], ["  Run it?  [Y] yes  [n] no"]);
}

#[test]
fn enter_takes_the_default_which_is_no_unless_the_caller_says_otherwise() {
    let (answer, capture) = answer(&run_it(), [key(KeyCode::Enter)]);
    assert_eq!(answer.choice, Choice::No);
    assert_eq!(answer.reason, Reason::Default);
    assert_eq!(last_row(&capture), "  Run it?  no");

    let (answer, _) = answer_with_default_yes([key(KeyCode::Enter)]);
    assert_eq!(answer.choice, Choice::Yes);
    assert_eq!(answer.reason, Reason::Default);
}

fn answer_with_default_yes(keys: impl IntoIterator<Item = KeyEvent>) -> (Answer, Capture) {
    answer(&run_it().default_yes(), keys)
}

#[test]
fn anything_that_is_not_an_offered_key_means_no() {
    let unrecognised = [
        key(KeyCode::Char('x')),
        key(KeyCode::Char(' ')),
        key(KeyCode::Tab),
        key(KeyCode::Up),
        key(KeyCode::Backspace),
        // Offered by other prompts, not by this one.
        key(KeyCode::Char('e')),
        key(KeyCode::Char('a')),
        key(KeyCode::Char('?')),
        // A modified letter is a shortcut, not the letter.
        ctrl('y'),
        KeyEvent::new(KeyCode::Char('y'), KeyModifiers::ALT),
    ];
    for pressed in unrecognised {
        // Even where Enter would have meant yes.
        let (answer, capture) = answer_with_default_yes([pressed]);
        assert_eq!(answer.choice, Choice::No, "{pressed:?}");
        assert_eq!(answer.reason, Reason::Unrecognised, "{pressed:?}");
        assert_eq!(last_row(&capture), "  Run it?  no (unrecognised key)");
    }
}

#[test]
fn a_paste_is_not_an_answer() {
    let capture = Capture::with_events(pipe(), terminal(80), [Event::Paste("y".into())]);
    let answer = run_it().default_yes().ask(capture.term());
    assert_eq!(answer.choice, Choice::No);
    assert_eq!(answer.reason, Reason::Unrecognised);
}

#[test]
fn keys_are_accepted_in_either_case() {
    let (answer, _) = answer(
        &run_it(),
        [KeyEvent::new(KeyCode::Char('Y'), KeyModifiers::SHIFT)],
    );
    assert!(answer.is_yes());
    let prompt = run_it().option(Choice::Explain);
    let (answer, capture) = answer_from(
        &prompt,
        KeyEvent::new(KeyCode::Char('?'), KeyModifiers::SHIFT),
    );
    assert_eq!(answer.choice, Choice::Explain);
    assert_eq!(last_row(&capture), "  Run it?  explain");
}

fn answer_from(prompt: &ChoicePrompt, pressed: KeyEvent) -> (Answer, Capture) {
    answer(prompt, [pressed])
}

#[test]
fn every_offered_choice_has_its_key() {
    let prompt = run_it()
        .option(Choice::Edit)
        .option(Choice::Always)
        .option(Choice::Diff)
        .option(Choice::Explain);
    for (pressed, choice, word) in [
        ('y', Choice::Yes, "yes"),
        ('n', Choice::No, "no"),
        ('e', Choice::Edit, "edit"),
        ('a', Choice::Always, "always"),
        ('d', Choice::Diff, "diff"),
        ('?', Choice::Explain, "explain"),
    ] {
        assert_eq!(choice.key(), pressed);
        let (answer, capture) = answer_from(&prompt, key(KeyCode::Char(pressed)));
        assert_eq!(answer.choice, choice);
        assert_eq!(answer.reason, Reason::Pressed);
        assert_eq!(last_row(&capture), format!("  Run it?  {word}"));
    }
}

#[test]
fn the_record_names_the_scope_an_always_was_given() {
    let prompt = run_it().option_labelled(Choice::Always, "always for `git status` this session");
    let (answer, capture) = answer(&prompt, typed("a"));
    assert_eq!(answer.choice, Choice::Always);
    assert_eq!(
        last_row(&capture),
        "  Run it?  always for `git status` this session"
    );
}

#[test]
fn escape_and_ctrl_c_and_ctrl_d_take_the_safe_choice() {
    let (answer, capture) = answer_with_default_yes([key(KeyCode::Esc)]);
    assert_eq!(answer.choice, Choice::No);
    assert_eq!(answer.reason, Reason::Dismissed(Dismissed::Escaped));
    assert!(!answer.is_interrupt());
    assert_eq!(last_row(&capture), "  Run it?  no");

    let (answer, capture) = answer_with_default_yes([ctrl('c')]);
    assert_eq!(answer.choice, Choice::No);
    assert!(answer.is_interrupt());
    assert_eq!(last_row(&capture), "  Run it?  no (interrupted)");

    let (answer, capture) = answer_with_default_yes([ctrl('d')]);
    assert_eq!(answer.choice, Choice::No);
    assert_eq!(answer.reason, Reason::Dismissed(Dismissed::EndOfInput));
    assert_eq!(last_row(&capture), "  Run it?  no (no answer)");
}

#[test]
fn a_terminal_that_stops_answering_means_no() {
    let (answer, capture) = answer_with_default_yes([]);
    assert_eq!(answer.choice, Choice::No);
    assert_eq!(answer.reason, Reason::Dismissed(Dismissed::EndOfInput));
    assert_eq!(last_row(&capture), "  Run it?  no (no answer)");
}

#[test]
fn without_a_terminal_the_answer_is_no_and_the_record_says_why() {
    // stderr redirected to a file: the record goes there as plain text.
    let capture = Capture::new(pipe(), pipe());
    let answer = run_it().default_yes().ask(capture.term());
    assert_eq!(answer.choice, Choice::No);
    assert_eq!(answer.reason, Reason::Dismissed(Dismissed::NoTerminal));
    assert_eq!(capture.err(), "  Run it?  no (no terminal to ask on)\n");

    // A terminal to write to, but no keyboard behind it.
    let capture = Capture::new(pipe(), terminal(80));
    let answer = run_it().default_yes().ask(capture.term());
    assert_eq!(answer.reason, Reason::Dismissed(Dismissed::NoTerminal));
    assert_eq!(
        rendered(&capture.err()),
        ["  Run it?  no (no terminal to ask on)", ""]
    );
}

#[test]
fn a_run_can_be_stopped_from_the_prompt() {
    let prompt = run_it().option(Choice::Quit).option(Choice::Explain);
    let (quit, capture) = answer(&prompt, typed("q"));
    assert_eq!(quit.choice, Choice::Quit);
    assert_eq!(quit.reason, Reason::Pressed);
    assert!(!quit.is_yes());
    assert!(!quit.is_interrupt());
    assert_eq!(
        screens(&capture.err())[0],
        ["  Run it?  [y] yes  [N] no  [?] explain  [q] quit"]
    );
    assert_eq!(last_row(&capture), "  Run it?  quit");

    // No skips one step; Ctrl-C is an interruption, not a choice.
    assert_eq!(answer(&prompt, typed("n")).0.choice, Choice::No);
    assert!(answer(&prompt, [ctrl('c')]).0.is_interrupt());
    // Where it is not offered, `q` is a key like any other.
    let (unknown, _) = answer_for("q");
    assert_eq!(unknown, Answer::no(Reason::Unrecognised));
}

#[test]
fn a_surface_with_its_own_screen_shows_the_prompt_and_judges_keys_itself() {
    let prompt = run_it().option(Choice::Edit);
    let look = colour(80);
    let line = prompt.line(&look);
    assert_eq!(text_of(&line), "  Run it?  [y] yes  [N] no  [e] edit");
    assert_eq!(span_style(&line, "N"), bold().fg(Color::Cyan));
    assert_eq!(span_style(&line, "y"), bold());
    assert_eq!(Choice::Edit.label(), "edit");

    let pressed = |choice| {
        Some(Answer {
            choice,
            reason: Reason::Pressed,
        })
    };
    assert_eq!(prompt.answer(key(KeyCode::Char('y'))), pressed(Choice::Yes));
    assert_eq!(
        prompt.answer(key(KeyCode::Char('E'))),
        pressed(Choice::Edit)
    );
    assert_eq!(
        prompt.answer(key(KeyCode::Enter)),
        Some(Answer {
            choice: Choice::No,
            reason: Reason::Default
        })
    );
    let no = |reason| Some(Answer::no(reason));
    assert_eq!(
        prompt.answer(key(KeyCode::Char('a'))),
        no(Reason::Unrecognised)
    );
    assert_eq!(prompt.answer(key(KeyCode::Tab)), no(Reason::Unrecognised));
    assert_eq!(prompt.answer(ctrl('y')), no(Reason::Unrecognised));
    assert_eq!(
        prompt.answer(key(KeyCode::Esc)),
        no(Reason::Dismissed(Dismissed::Escaped))
    );
    assert_eq!(
        prompt.answer(ctrl('c')),
        no(Reason::Dismissed(Dismissed::Interrupted))
    );
    assert_eq!(
        prompt.answer(ctrl('d')),
        no(Reason::Dismissed(Dismissed::EndOfInput))
    );
    // Not attempts to answer: the prompt stays open.
    assert_eq!(prompt.answer(key(KeyCode::CapsLock)), None);
    let released = KeyEvent::new_with_kind(
        KeyCode::Char('y'),
        KeyModifiers::NONE,
        KeyEventKind::Release,
    );
    assert_eq!(prompt.answer(released), None);

    let edit = Answer {
        choice: Choice::Edit,
        reason: Reason::Pressed,
    };
    assert_eq!(text_of(&prompt.record(&edit, &look)), "  Run it?  edit");
    assert_eq!(
        text_of(&prompt.record(&Answer::no(Reason::Unrecognised), &look)),
        "  Run it?  no (unrecognised key)"
    );
}

#[test]
fn a_question_too_long_for_the_terminal_loses_its_middle_not_its_choices() {
    let path = format!("src/{}main.rs", "very_long_directory_name/".repeat(14));
    let question = format!("Write changes to {path}?");
    let prompt = ChoicePrompt::new(question.clone())
        .option_labelled(Choice::Always, "always this session")
        .option(Choice::Diff);
    let capture = keyed(20, typed("n"));
    prompt.ask(capture.term());
    let frame = &screens(&capture.err())[0];
    // 24 rows: a frame of 23 can still be erased whole.
    assert!(frame.len() <= 23, "{frame:?}");
    assert!(frame.iter().all(|row| row.width() < 20), "{frame:?}");
    assert!(frame[0].starts_with("  Write changes"), "{frame:?}");
    let unbroken: String = frame.concat().split_whitespace().collect();
    for kept in [
        "very_long",
        "…",
        "main.rs?",
        "[y]yes",
        "[N]no",
        "[a]alwaysthissession",
        "[d]diff",
    ] {
        assert!(
            unbroken.contains(kept),
            "{kept:?} is missing from {frame:?}"
        );
    }
    // The record has the question whole, in indented rows that fit
    // instead of rows the terminal breaks at its edge.
    let record = rendered(&capture.err());
    assert!(record.iter().all(|row| row.width() < 20), "{record:?}");
    assert!(
        record[1..]
            .iter()
            .all(|row| row.is_empty() || row.starts_with("    "))
    );
    let words = |text: &str| text.split_whitespace().collect::<String>();
    assert_eq!(words(&record.concat()), words(&format!("{question}  no")));
}

#[test]
fn a_lock_key_alone_does_not_answer() {
    let (answer, _) = answer(&run_it(), [key(KeyCode::CapsLock), key(KeyCode::Char('y'))]);
    assert!(answer.is_yes());
}

#[test]
fn a_prompt_fits_a_narrow_terminal_by_wrapping() {
    let prompt = run_it().option(Choice::Edit).option(Choice::Explain);
    let capture = keyed(30, typed("e"));
    assert_eq!(prompt.ask(capture.term()).choice, Choice::Edit);
    let frame = &screens(&capture.err())[0];
    assert_eq!(
        frame,
        &["  Run it?  [y] yes  [N] no", "  [e] edit  [?] explain"]
    );
    // Both rows of the prompt are replaced by the record.
    assert_eq!(rendered(&capture.err()), ["  Run it?  edit", ""]);
}

#[test]
fn a_prompt_marks_the_default_with_the_accent_and_keys_in_bold() {
    let colour = Caps::new(ColorLevel::Ansi16, true, Some(80), true);
    let capture = Capture::with_keys(pipe(), colour, typed("n"));
    run_it().ask(capture.term());
    let written = capture.err();
    assert!(written.contains("\x1b[1my\x1b[0m"), "{written:?}");
    assert!(written.contains("\x1b[1;36mN\x1b[0m"), "{written:?}");
    assert!(written.contains("\x1b[36mno\x1b[0m"), "{written:?}");
}

#[test]
fn a_prompt_takes_over_from_a_spinner_and_gives_the_line_back() {
    let capture = keyed(80, typed("y"));
    let err = capture.term().err();
    let pin = err.pin().expect("stderr is a terminal");
    err.set_pin(pin, &"working".into());
    run_it().ask(capture.term());
    let states = screens(&capture.err());
    assert!(states.contains(&vec!["  Run it?  [y] yes  [N] no".to_owned()]));
    assert_eq!(rendered(&capture.err()), ["  Run it?  yes", "working"]);
}

#[test]
fn a_prompt_starts_on_a_line_of_its_own() {
    let capture = keyed(80, typed("y"));
    capture.term().err().fragment("half a line").unwrap();
    run_it().ask(capture.term());
    assert_eq!(
        rendered(&capture.err()),
        ["half a line", "  Run it?  yes", ""]
    );
}

fn providers() -> Select {
    Select::new("Provider")
        .item("openai", "OpenAI and compatible servers")
        .item("anthropic", "Claude models")
        .item("gemini", "Gemini models")
        .item("openclaw", "a remote agent gateway")
}

fn pick(
    select: &Select,
    keys: impl IntoIterator<Item = KeyEvent>,
) -> (Result<usize, Dismissed>, Capture) {
    let capture = keyed(80, keys);
    let picked = select.pick(capture.term());
    (picked, capture)
}

const LIST_HINTS: &str = "  up/down move · enter select · type to filter · esc cancel";

#[test]
fn a_list_opens_on_its_starting_item_with_aligned_rows() {
    let (picked, capture) = pick(&providers().starting_at(1), [key(KeyCode::Enter)]);
    assert_eq!(picked, Ok(1));
    assert_eq!(
        screens(&capture.err())[0],
        [
            "  Provider",
            "    openai     OpenAI and compatible servers",
            "  ❯ anthropic  Claude models",
            "    gemini     Gemini models",
            "    openclaw   a remote agent gateway",
            LIST_HINTS,
        ]
    );
    assert_eq!(rendered(&capture.err()), ["  Provider  anthropic", ""]);
}

#[test]
fn arrows_and_j_k_move_through_a_list() {
    let down_twice = [
        key(KeyCode::Down),
        key(KeyCode::Char('j')),
        key(KeyCode::Enter),
    ];
    assert_eq!(pick(&providers(), down_twice).0, Ok(2));
    let back_up = keys([
        typed("jjj"),
        typed("k"),
        vec![key(KeyCode::Up), key(KeyCode::Enter)],
    ]);
    assert_eq!(pick(&providers(), back_up).0, Ok(1));
    // The ends are ends.
    let past_the_end = keys([typed("jjjjjjj"), vec![key(KeyCode::Enter)]]);
    assert_eq!(pick(&providers(), past_the_end).0, Ok(3));
    let past_the_start = [key(KeyCode::Up), ctrl('p'), key(KeyCode::Enter)];
    assert_eq!(pick(&providers(), past_the_start).0, Ok(0));
    let jumps = [key(KeyCode::End), key(KeyCode::Enter)];
    assert_eq!(pick(&providers(), jumps).0, Ok(3));
    let home = [
        key(KeyCode::End),
        key(KeyCode::Home),
        ctrl('n'),
        key(KeyCode::Enter),
    ];
    assert_eq!(pick(&providers(), home).0, Ok(1));
}

#[test]
fn typing_filters_a_list_and_enter_returns_the_original_index() {
    let (picked, capture) = pick(
        &providers(),
        keys([typed("GEM"), vec![key(KeyCode::Enter)]]),
    );
    assert_eq!(picked, Ok(2));
    let states = screens(&capture.err());
    assert_eq!(
        states[3],
        [
            "  Provider  filter: GEM",
            "  ❯ gemini     Gemini models",
            "  up/down move · enter select · type to filter · esc clear filter",
        ]
    );
    // The detail is searched too, and once something is typed j is a letter.
    let (picked, capture) = pick(
        &providers(),
        keys([
            typed("agent"),
            typed("j"),
            vec![key(KeyCode::Backspace), key(KeyCode::Enter)],
        ]),
    );
    assert_eq!(picked, Ok(3));
    let states = screens(&capture.err());
    assert_eq!(states[6][0], "  Provider  filter: agentj");
    assert_eq!(states[6][1], "    no matches");
}

#[test]
fn enter_does_nothing_while_nothing_matches() {
    let (picked, _) = pick(
        &providers(),
        keys([
            typed("zzz"),
            vec![
                key(KeyCode::Enter),
                key(KeyCode::Enter),
                ctrl('u'),
                key(KeyCode::Enter),
            ],
        ]),
    );
    assert_eq!(picked, Ok(0));
}

#[test]
fn escape_clears_the_filter_first_and_then_cancels() {
    let (picked, capture) = pick(
        &providers(),
        keys([typed("gem"), vec![key(KeyCode::Esc), key(KeyCode::Esc)]]),
    );
    assert_eq!(picked, Err(Dismissed::Escaped));
    let states = screens(&capture.err());
    assert_eq!(states[4][0], "  Provider");
    assert_eq!(states[4].len(), 6);
    assert_eq!(rendered(&capture.err()), ["  Provider  cancelled", ""]);
}

#[test]
fn a_list_can_be_left_without_choosing() {
    let (picked, capture) = pick(&providers(), [ctrl('c')]);
    assert_eq!(picked, Err(Dismissed::Interrupted));
    assert_eq!(rendered(&capture.err()), ["  Provider  interrupted", ""]);
    assert_eq!(
        pick(&providers(), [ctrl('d')]).0,
        Err(Dismissed::EndOfInput)
    );
    assert_eq!(pick(&providers(), []).0, Err(Dismissed::EndOfInput));

    let capture = Capture::plain();
    assert_eq!(providers().pick(capture.term()), Err(Dismissed::NoTerminal));
    assert_eq!(capture.err(), "  Provider  no terminal to ask on\n");
}

#[test]
fn a_long_list_scrolls_inside_a_window() {
    let mut sessions = Select::new("Session");
    for number in 1..=30 {
        sessions = sessions.item(format!("session-{number:02}"), "");
    }
    let (picked, capture) = pick(
        &sessions,
        [
            key(KeyCode::PageDown),
            key(KeyCode::Down),
            key(KeyCode::Enter),
        ],
    );
    assert_eq!(picked, Ok(11));
    let states = screens(&capture.err());
    // Title, ten rows, position, key hints: under the 24 rows of the screen.
    assert_eq!(states[0].len(), 13);
    assert_eq!(states[0][1], "  ❯ session-01");
    assert_eq!(states[0][10], "    session-10");
    assert_eq!(states[0][11], "    1-10 of 30");
    assert_eq!(states[1][10], "  ❯ session-11");
    assert_eq!(states[1][11], "    2-11 of 30");
    assert_eq!(states[2][10], "  ❯ session-12");
    assert_eq!(states[2][11], "    3-12 of 30");
}

#[test]
fn a_list_never_overflows_a_narrow_terminal() {
    let capture = keyed(30, [key(KeyCode::Enter)]);
    assert_eq!(providers().pick(capture.term()), Ok(0));
    let frame = &screens(&capture.err())[0];
    assert_eq!(frame[1], "  ❯ openai     OpenAI and co…");
    assert_eq!(frame[5], "  up/down move · enter select");
    assert!(frame.iter().all(|row| row.width() < 30), "{frame:?}");
}

#[test]
fn backspace_in_a_filter_takes_a_whole_emoji() {
    let (picked, capture) = pick(
        &providers(),
        keys([
            typed("gem🇫🇷"),
            vec![key(KeyCode::Backspace), key(KeyCode::Enter)],
        ]),
    );
    assert_eq!(picked, Ok(2));
    let states = screens(&capture.err());
    assert_eq!(states[6][0], "  Provider  filter: gem");
}

#[test]
fn a_pasted_filter_is_taken_whole() {
    let capture = Capture::with_events(
        pipe(),
        terminal(80),
        [
            Event::Paste("open\nclaw".into()),
            Event::Key(key(KeyCode::Enter)),
        ],
    );
    assert_eq!(providers().pick(capture.term()), Ok(3));
}

fn read_text(
    input: &TextInput,
    keys: impl IntoIterator<Item = KeyEvent>,
) -> (Result<String, Dismissed>, Capture) {
    let capture = keyed(80, keys);
    let read = input.read(capture.term());
    (read, capture)
}

fn name() -> TextInput {
    TextInput::new("Session name")
}

fn enter() -> Vec<KeyEvent> {
    vec![key(KeyCode::Enter)]
}

#[test]
fn a_line_is_typed_and_confirmed_with_enter() {
    let (read, capture) = read_text(&name(), keys([typed("bugfix"), enter()]));
    assert_eq!(read.as_deref(), Ok("bugfix"));
    assert_eq!(
        screens(&capture.err())[0],
        ["  Session name", "  enter confirm · esc cancel"]
    );
    assert_eq!(rendered(&capture.err()), ["  Session name  bugfix", ""]);
}

#[test]
fn enter_keeps_the_initial_value_and_typing_edits_it() {
    let existing = name().initial("bugfix");
    assert_eq!(read_text(&existing, enter()).0.as_deref(), Ok("bugfix"));
    let (read, _) = read_text(&existing, keys([typed("-2"), enter()]));
    assert_eq!(read.as_deref(), Ok("bugfix-2"));
    let (read, capture) = read_text(&name(), enter());
    assert_eq!(read.as_deref(), Ok(""));
    assert_eq!(rendered(&capture.err()), ["  Session name  (empty)", ""]);
}

#[test]
fn the_usual_editing_keys_work() {
    let edit = |keys_pressed: Vec<KeyEvent>| {
        read_text(
            &name().initial("one two three"),
            keys([keys_pressed, enter()]),
        )
        .0
        .expect("enter confirms")
    };
    assert_eq!(edit(vec![key(KeyCode::Backspace)]), "one two thre");
    assert_eq!(
        edit(vec![
            key(KeyCode::Left),
            key(KeyCode::Left),
            key(KeyCode::Char('X'))
        ]),
        "one two thrXee"
    );
    assert_eq!(
        edit(vec![key(KeyCode::Home), key(KeyCode::Delete)]),
        "ne two three"
    );
    assert_eq!(
        edit(vec![ctrl('a'), key(KeyCode::Right), ctrl('d')]),
        "oe two three"
    );
    assert_eq!(
        edit(vec![key(KeyCode::Home), ctrl('e'), key(KeyCode::Char('!'))]),
        "one two three!"
    );
    assert_eq!(edit(vec![ctrl('w')]), "one two ");
    assert_eq!(edit(vec![ctrl('w'), ctrl('w')]), "one ");
    assert_eq!(edit(vec![ctrl('u')]), "");
    assert_eq!(
        edit(vec![key(KeyCode::Left), key(KeyCode::Left), ctrl('k')]),
        "one two thr"
    );
    assert_eq!(edit(vec![key(KeyCode::Left), ctrl('u')]), "e");
    // Keys that mean nothing here change nothing.
    assert_eq!(
        edit(vec![
            key(KeyCode::Up),
            key(KeyCode::Tab),
            key(KeyCode::F(5))
        ]),
        "one two three"
    );
    assert_eq!(
        edit(vec![KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT)]),
        "one two three"
    );
}

#[test]
fn the_cursor_moves_by_whole_characters() {
    // "é" as e + combining accent, then a wide character.
    let (read, _) = read_text(
        &name().initial("e\u{301}日"),
        [
            key(KeyCode::Left),
            key(KeyCode::Left),
            key(KeyCode::Char('x')),
            key(KeyCode::Right),
            key(KeyCode::Backspace),
            key(KeyCode::Enter),
        ],
    );
    assert_eq!(read.as_deref(), Ok("x日"));
}

#[test]
fn backspace_and_the_arrows_take_a_whole_emoji() {
    let family = "👨\u{200d}👩\u{200d}👧";
    // Typed as a terminal sends it: one code point after another.
    let erase_last = |text: &str| {
        read_text(
            &name(),
            keys([typed(text), vec![key(KeyCode::Backspace)], enter()]),
        )
        .0
    };
    assert_eq!(erase_last(&format!("a{family}")).as_deref(), Ok("a"));
    assert_eq!(erase_last("a🇫🇷").as_deref(), Ok("a"));
    assert_eq!(erase_last("a👍🏽").as_deref(), Ok("a"));
    assert_eq!(erase_last("a🏳\u{fe0f}\u{200d}🌈").as_deref(), Ok("a"));

    let (read, _) = read_text(
        &name().initial(format!("{family}!")),
        [
            key(KeyCode::Left),
            key(KeyCode::Left),
            key(KeyCode::Char('x')),
            key(KeyCode::Right),
            key(KeyCode::Delete),
            key(KeyCode::Enter),
        ],
    );
    assert_eq!(read, Ok(format!("x{family}")));
}

#[test]
fn characters_typed_with_altgr_are_text_on_windows() {
    let alt_gr = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL | KeyModifiers::ALT);
    // `d` first: on an empty line Ctrl-D alone would end the input.
    let address = keys([
        vec![alt_gr('d')],
        typed("user"),
        vec![alt_gr('@')],
        typed("host"),
        vec![alt_gr('\\'), alt_gr('{')],
        enter(),
    ]);
    // Only the Windows console reports AltGr as Ctrl with Alt. A terminal
    // elsewhere sends the character itself, and Ctrl with Alt is a shortcut.
    let expected = if cfg!(windows) {
        "duser@host\\{"
    } else {
        "userhost"
    };
    assert_eq!(
        read_text(&name(), address.clone()).0.as_deref(),
        Ok(expected)
    );
    let (secret, _) = read_secret(address.into_iter().map(Event::Key));
    assert_eq!(secret.as_deref(), Ok(expected));

    let accounts = Select::new("Account")
        .item("alice", "")
        .item("bob@example.com", "");
    let (picked, _) = pick(&accounts, [alt_gr('@'), key(KeyCode::Enter)]);
    assert_eq!(picked, Ok(if cfg!(windows) { 1 } else { 0 }));
}

#[test]
fn the_cursor_sits_where_the_next_character_goes() {
    let (_, capture) = read_text(
        &name().initial("bugfix"),
        [key(KeyCode::Left), key(KeyCode::Left), key(KeyCode::Enter)],
    );
    let written = capture.err();
    // Row 0 of two, 16 columns of label and gap, then the text.
    assert!(written.contains("\x1b[1A\r\x1b[22C"), "{written:?}");
    assert!(written.contains("\x1b[1A\r\x1b[21C"));
    assert!(written.contains("\x1b[1A\r\x1b[20C"));
}

#[test]
fn a_line_can_be_abandoned() {
    let (read, capture) = read_text(&name(), keys([typed("abc"), vec![key(KeyCode::Esc)]]));
    assert_eq!(read, Err(Dismissed::Escaped));
    assert_eq!(rendered(&capture.err()), ["  Session name  cancelled", ""]);
    assert_eq!(
        read_text(&name(), [ctrl('c')]).0,
        Err(Dismissed::Interrupted)
    );
    assert_eq!(
        read_text(&name(), [ctrl('d')]).0,
        Err(Dismissed::EndOfInput)
    );
    assert_eq!(
        read_text(&name(), typed("abc")).0,
        Err(Dismissed::EndOfInput)
    );
    let capture = Capture::plain();
    assert_eq!(name().read(capture.term()), Err(Dismissed::NoTerminal));
}

#[test]
fn a_pasted_line_break_does_not_submit() {
    let capture = Capture::with_events(
        pipe(),
        terminal(80),
        [
            Event::Paste("first line\r\nsecond\tline\n".into()),
            Event::Key(key(KeyCode::Char('!'))),
            Event::Key(key(KeyCode::Enter)),
        ],
    );
    assert_eq!(
        name().read(capture.term()).as_deref(),
        Ok("first line  second line!")
    );
}

#[test]
fn a_long_line_scrolls_to_keep_the_cursor_in_view() {
    let capture = keyed(
        30,
        keys([typed("a-rather-long-session-name-indeed"), enter()]),
    );
    let read = name().read(capture.term());
    assert_eq!(read.as_deref(), Ok("a-rather-long-session-name-indeed"));
    let states = screens(&capture.err());
    let last_frame = &states[states.len() - 2];
    assert_eq!(last_frame[0], "  Session name  …name-indeed");
    for state in &states[..states.len() - 1] {
        assert!(state.iter().all(|row| row.width() < 30), "{state:?}");
    }
}

fn read_secret(events: impl IntoIterator<Item = Event>) -> (Result<String, Dismissed>, Capture) {
    let capture = Capture::with_events(pipe(), terminal(80), events);
    let read = SecretInput::new("API key").read(capture.term());
    (read, capture)
}

#[test]
fn a_secret_is_never_shown() {
    let secret = "sk-live-4f9a";
    let events = keys([typed(secret), enter()]).into_iter().map(Event::Key);
    let (read, capture) = read_secret(events);
    assert_eq!(read.as_deref(), Ok(secret));
    let written = capture.err();
    for window in 3..=secret.len() {
        assert!(!written.contains(&secret[..window]), "{written:?}");
    }
    let states = screens(&written);
    assert_eq!(states[3][0], "  API key  •••");
    assert_eq!(rendered(&written), ["  API key  •••• (12 characters)", ""]);
}

#[test]
fn a_pasted_secret_loses_its_line_break_and_does_not_submit_early() {
    let (read, capture) = read_secret([
        Event::Paste("sk-test-12345\n".into()),
        Event::Key(key(KeyCode::Enter)),
    ]);
    assert_eq!(read.as_deref(), Ok("sk-test-12345"));
    assert!(!capture.err().contains("sk-test"));

    let (read, _) = read_secret([Event::Paste("abc\ndef".into())]);
    assert_eq!(read, Err(Dismissed::EndOfInput));
}

#[test]
fn an_empty_or_cancelled_secret_is_recorded_as_such() {
    let (read, capture) = read_secret([Event::Key(key(KeyCode::Enter))]);
    assert_eq!(read.as_deref(), Ok(""));
    assert_eq!(rendered(&capture.err()), ["  API key  (empty)", ""]);
    let (read, capture) = read_secret([
        Event::Key(key(KeyCode::Char('x'))),
        Event::Key(key(KeyCode::Esc)),
    ]);
    assert_eq!(read, Err(Dismissed::Escaped));
    assert_eq!(rendered(&capture.err()), ["  API key  cancelled", ""]);
    let (_, capture) = read_secret([
        Event::Key(key(KeyCode::Char('x'))),
        Event::Key(key(KeyCode::Enter)),
    ]);
    assert_eq!(
        rendered(&capture.err()),
        ["  API key  •••• (1 character)", ""]
    );
}

#[test]
fn a_spinner_shows_nothing_when_stderr_is_not_a_terminal() {
    let capture = Capture::plain();
    let spinner = Spinner::start(capture.term(), "asking the model");
    spinner.set_label("still asking");
    drop(spinner);
    assert_eq!(capture.err(), "");
    assert_eq!(capture.out(), "");
}

#[test]
fn a_spinner_leaves_nothing_behind() {
    let capture = Capture::new(pipe(), terminal(80));
    let spinner = Spinner::start(capture.term(), "asking the model");
    capture
        .term()
        .err()
        .line("a line printed meanwhile")
        .unwrap();
    drop(spinner);
    // Whether or not it got to draw before it was stopped.
    assert_eq!(rendered(&capture.err()), ["a line printed meanwhile", ""]);
}

fn sessions() -> Table {
    let mut table = Table::new(["name", "kind", "preview"]);
    table
        .row(["bugfix", "code", "refactor the logging module"])
        .row(["notes", "chat", "what is a monad"]);
    table
}

#[test]
fn a_table_aligns_its_columns_with_two_spaces_between() {
    assert_eq!(
        shown(&sessions(), &plain(80)),
        [
            "name    kind  preview",
            "bugfix  code  refactor the logging module",
            "notes   chat  what is a monad",
        ]
    );
    assert!(!sessions().is_empty());
    let empty = Table::new(["name", "kind"]);
    assert!(empty.is_empty());
    assert_eq!(shown(&empty, &plain(80)), ["name  kind"]);
}

#[test]
fn a_table_header_is_dim_and_cells_keep_their_style() {
    let mut table = Table::new(["name", "state"]);
    table.row([
        Line::raw("build"),
        Line::from(Span::styled("failed", bold())),
    ]);
    let lines = table.render(&colour(80)).lines;
    assert!(
        lines[0]
            .spans
            .iter()
            .filter(|s| !s.content.trim().is_empty())
            .all(|span| span.style == dim())
    );
    assert_eq!(span_style(&lines[1], "failed"), bold());
}

#[test]
fn a_table_counts_columns_not_characters() {
    let mut table = Table::new(["名前", "kind"]);
    table.row(["日本語", "chat"]).row(["cafe\u{301}", "code"]);
    assert_eq!(
        shown(&table, &plain(80)),
        ["名前    kind", "日本語  chat", "cafe\u{301}    code"]
    );
}

#[test]
fn a_table_shortens_its_widest_column_to_fit() {
    assert_eq!(
        shown(&sessions(), &plain(30)),
        [
            "name    kind  preview",
            "bugfix  code  refactor the lo…",
            "notes   chat  what is a monad",
        ]
    );
    for width in 20..60 {
        for row in shown(&sessions(), &plain(width)) {
            assert!(row.width() <= width, "{width}: {row:?}");
        }
    }
}

#[test]
fn a_column_kept_whole_is_never_cut_and_the_rest_give_way_first() {
    let mut table = Table::new(["name", "kind", "updated", "detail"]).whole([0, 1, 2]);
    table
        .row([
            "a-much-longer-session-name-here",
            "chat",
            "2026-12-10 10:05",
            "2 messages · The build failed because",
        ])
        .row(["refactor-logging", "code", "2026-12-09 18:40", "5 messages"]);
    let at = |width| shown(&table, &plain(width));
    assert_eq!(
        at(72)[1],
        "a-much-longer-session-name-here  chat  2026-12-10 10:05  2 messages · T…"
    );
    // With no room left for the detail the rows become records, names
    // whole.
    let narrow = at(40);
    assert!(
        narrow.contains(&"name     a-much-longer-session-name-here".to_owned()),
        "{narrow:?}"
    );
    assert!(
        narrow.contains(&"updated  2026-12-10 10:05".to_owned()),
        "{narrow:?}"
    );
}

#[test]
fn a_table_too_narrow_for_columns_lists_each_row() {
    let mut table = Table::new(["name", "kind", "updated", "preview"]);
    table
        .row([
            "bugfix",
            "code",
            "2 days ago",
            "refactor the logging module",
        ])
        .row(["notes", "chat", "today", "what is a monad"]);
    assert_eq!(
        shown(&table, &plain(28)),
        [
            "name     bugfix",
            "kind     code",
            "updated  2 days ago",
            "preview  refactor the",
            "         logging module",
            "",
            "name     notes",
            "kind     chat",
            "updated  today",
            "preview  what is a monad",
        ]
    );
}

#[test]
fn a_table_is_never_shortened_in_a_pipe() {
    let capture = Capture::new(Caps::new(ColorLevel::None, true, Some(20), false), pipe());
    capture.term().out().show(&sessions()).unwrap();
    assert_eq!(
        capture.out(),
        "name    kind  preview\nbugfix  code  refactor the logging module\nnotes   chat  what is a monad\n"
    );
}

#[test]
fn a_table_copes_with_ragged_rows() {
    let mut table = Table::new(["name", "kind"]);
    table.row(["only-a-name"]).row(["a", "b", "an extra cell"]);
    assert_eq!(
        shown(&table, &plain(80)),
        [
            "name         kind",
            "only-a-name",
            "a            b     an extra cell",
        ]
    );
}

#[test]
fn key_values_align_and_wrap_under_the_value() {
    let mut list = KeyValues::new();
    list.entry("provider", "openai")
        .entry(
            "config file",
            "/Users/someone/.config/gpterminal/config.yaml",
        )
        .entry("unset", "");
    assert_eq!(
        shown(&list, &plain(80)),
        [
            "provider     openai",
            "config file  /Users/someone/.config/gpterminal/config.yaml",
            "unset",
        ]
    );
    assert_eq!(
        shown(&list, &plain(40)),
        [
            "provider     openai",
            "config file  /Users/someone/.config/gpte",
            "             rminal/config.yaml",
            "unset",
        ]
    );
    let lines = list.render(&colour(80)).lines;
    assert_eq!(lines[0].spans[0].style, dim());
    assert_eq!(span_style(&lines[0], "openai"), Style::new());
}

#[test]
fn a_line_break_in_a_cell_or_a_value_is_shown_not_dropped() {
    let mut table = Table::new(["name", "preview"]);
    table.row(["notes", "what is a monad\nand why"]);
    assert_eq!(
        shown(&table, &plain(80)),
        ["name   preview", "notes  what is a monad\\nand why"]
    );
    let mut settings = KeyValues::new();
    settings.entry("system prompt", "be brief\nanswer in French");
    assert_eq!(
        shown(&settings, &plain(80)),
        ["system prompt  be brief\\nanswer in French"]
    );
}

#[test]
fn key_values_whose_values_would_lose_their_column_go_under_their_keys() {
    let mut groups = KeyValues::new();
    groups.entry("Ask", "chat  learn").entry(
        "Setup and maintenance",
        "setup  config  doctor  init  completion",
    );
    // At 40 columns a wrapped value could not hang under its column, so
    // every value goes under its key.
    assert_eq!(
        shown(&groups, &plain(40)),
        [
            "Ask",
            "  chat  learn",
            "Setup and maintenance",
            "  setup  config  doctor  init",
            "  completion",
        ]
    );
    // Where each fits beside its key, the column stays.
    let mut short = KeyValues::new();
    short
        .entry("Ask", "chat  learn")
        .entry("Setup and maintenance", "setup  config");
    assert_eq!(
        shown(&short, &plain(40)),
        [
            "Ask                    chat  learn",
            "Setup and maintenance  setup  config",
        ]
    );
}

#[test]
fn key_values_stack_when_there_is_no_room_beside_the_key() {
    let mut list = KeyValues::new();
    list.entry("effective endpoint", "https://api.openai.com/v1");
    assert_eq!(
        shown(&list, &plain(24)),
        ["effective endpoint", "  https://api.openai.com", "  /v1"]
    );
}

#[test]
fn a_heading_is_bold_after_a_blank_line() {
    let lines = Heading::new("Sessions").render(&plain(80)).lines;
    assert_eq!(rows(&lines), ["", "Sessions"]);
    assert_eq!(span_style(&lines[1], "Sessions"), bold());
}

fn hints() -> KeyHints {
    KeyHints::new([
        ("enter", "send"),
        ("alt+enter", "newline"),
        ("esc", "cancel"),
    ])
}

#[test]
fn key_hints_show_keys_in_bold_and_the_rest_dim() {
    let line = hints().line(&plain(80));
    assert_eq!(
        text_of(&line),
        "enter send · alt+enter newline · esc cancel"
    );
    assert_eq!(span_style(&line, "enter"), bold());
    assert_eq!(span_style(&line, " send"), dim());
    assert_eq!(span_style(&line, " · "), dim());
    assert_eq!(
        shown(&hints(), &look(ColorLevel::None, &Glyphs::ASCII, 80)),
        ["enter send - alt+enter newline - esc cancel"]
    );
}

#[test]
fn key_hints_drop_the_least_important_to_stay_on_one_line() {
    assert_eq!(
        text_of(&hints().line(&plain(42))),
        "enter send · alt+enter newline"
    );
    assert_eq!(text_of(&hints().line(&plain(12))), "enter send");
    assert_eq!(text_of(&hints().line(&plain(5))), "");
    for width in 0..50 {
        assert!(layout::line_width(&hints().line(&plain(width))) <= width);
    }
}

/// A step of a flow says that Esc goes back, before and after; the step
/// that ends the flow says cancel.
#[test]
fn a_step_of_a_flow_labels_esc_back_and_records_back() {
    let step = providers().escape(Escape::Back);
    let (picked, capture) = pick(&step, [key(KeyCode::Esc)]);
    assert_eq!(picked, Err(Dismissed::Escaped));
    let shown = screens(&capture.err());
    assert!(
        shown[0]
            .last()
            .is_some_and(|hints| hints.ends_with("esc back")),
        "{shown:?}"
    );
    assert_eq!(rendered(&capture.err()), ["  Provider  back", ""]);
    // Ctrl-C is no step back.
    let (_, capture) = pick(&step, [ctrl('c')]);
    assert_eq!(rendered(&capture.err()), ["  Provider  interrupted", ""]);

    let (read, capture) = read_text(&name().escape(Escape::Back), [key(KeyCode::Esc)]);
    assert_eq!(read, Err(Dismissed::Escaped));
    let shown = screens(&capture.err());
    assert_eq!(shown[0][1], "  enter confirm · esc back");
    assert_eq!(rendered(&capture.err()), ["  Session name  back", ""]);

    let capture = keyed(80, [key(KeyCode::Esc)]);
    let read = SecretInput::new("API key")
        .escape(Escape::Back)
        .read(capture.term());
    assert_eq!(read, Err(Dismissed::Escaped));
    assert_eq!(rendered(&capture.err()), ["  API key  back", ""]);

    let (answer, capture) = answer(&run_it().escape(Escape::Back), [key(KeyCode::Esc)]);
    assert_eq!(answer.choice, Choice::No);
    assert_eq!(last_row(&capture), "  Run it?  back");

    // Standing alone, Esc still cancels.
    let (_, capture) = pick(&providers(), [key(KeyCode::Esc)]);
    assert_eq!(rendered(&capture.err()), ["  Provider  cancelled", ""]);
}

#[test]
fn a_url_is_shown_as_typed_and_recorded_without_its_password() {
    let url = "https://me:hunter22@gateway.example/v1";
    let (read, capture) = read_text(
        &TextInput::new("Base URL").url(),
        keys([typed(url), enter()]),
    );
    assert_eq!(read.as_deref(), Ok(url));
    let shown = screens(&capture.err());
    assert!(
        shown
            .iter()
            .any(|screen| screen[0].ends_with("me:hunter22@gateway.example/v1")),
        "{shown:?}"
    );
    let record = rendered(&capture.err());
    assert_eq!(record.len(), 2, "{record:?}");
    assert!(
        record[0].starts_with("  Base URL  https://me:"),
        "{record:?}"
    );
    assert!(record[0].ends_with("@gateway.example/v1"), "{record:?}");
    assert!(!record[0].contains("hunter22"), "{record:?}");
}
