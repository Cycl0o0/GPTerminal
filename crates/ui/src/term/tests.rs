use gpterminal_core::MapEnv;
use ratatui::style::{Color, Modifier, Style};

use super::*;
use crate::components::{ChoicePrompt, Select, Status, TextInput};

/// What a terminal would show after receiving `output`: the rows of the
/// screen down to the cursor or the last row with text on it, with the
/// cursor movements and erasures applied. Every character is taken to be
/// one column wide.
pub(crate) fn rendered(output: &str) -> Vec<String> {
    let mut rows: Vec<Vec<char>> = vec![Vec::new()];
    let (mut row, mut column) = (0usize, 0usize);
    let mut chars = output.chars();
    while let Some(c) = chars.next() {
        match c {
            '\r' => column = 0,
            '\n' => {
                row += 1;
                column = 0;
                if rows.len() <= row {
                    rows.push(Vec::new());
                }
            }
            '\x1b' => {
                assert_eq!(chars.next(), Some('['), "only CSI sequences are written");
                let mut parameters = String::new();
                let kind = loop {
                    let c = chars.next().expect("an unfinished escape sequence");
                    if c.is_ascii_alphabetic() {
                        break c;
                    }
                    parameters.push(c);
                };
                let count = parameters.parse::<usize>().unwrap_or(1);
                match kind {
                    'A' => row = row.checked_sub(count).expect("moved above the screen"),
                    'B' => {
                        row += count;
                        assert!(row < rows.len(), "moved below what was written");
                    }
                    'C' => column += count,
                    'K' if parameters == "2" => rows[row].clear(),
                    'K' => rows[row].truncate(column),
                    'J' => {
                        rows[row].truncate(column);
                        rows.truncate(row + 1);
                    }
                    'm' | 'h' | 'l' => {}
                    other => panic!("unexpected escape sequence ending in {other:?}"),
                }
            }
            c => {
                let line = &mut rows[row];
                while line.len() < column {
                    line.push(' ');
                }
                if column < line.len() {
                    line[column] = c;
                } else {
                    line.push(c);
                }
                column += 1;
            }
        }
    }
    // An erased row below the cursor looks like one never written to.
    let written = rows.iter().rposition(|row| !row.is_empty()).unwrap_or(0);
    rows.truncate(row.max(written) + 1);
    rows.into_iter()
        .map(|row| row.into_iter().collect::<String>().trim_end().to_owned())
        .collect()
}

/// The screen after each frame drawn or erased, in order. Drawing ends by
/// clearing what lies below the cursor; erasing clears whole rows, the last
/// of them being the one that no step down follows.
pub(crate) fn screens(output: &str) -> Vec<Vec<String>> {
    const CLEAR_BELOW: &str = "\x1b[J";
    const CLEAR_ROW: &str = "\x1b[2K";
    const NEXT_ROW: &str = "\x1b[1B";
    let drawn = output
        .match_indices(CLEAR_BELOW)
        .map(|(index, _)| index + CLEAR_BELOW.len());
    let erased = output
        .match_indices(CLEAR_ROW)
        .map(|(index, _)| index + CLEAR_ROW.len())
        .filter(|&end| !output[end..].starts_with(NEXT_ROW));
    let mut ends: Vec<usize> = drawn.chain(erased).collect();
    ends.sort_unstable();
    ends.into_iter()
        .map(|end| rendered(&output[..end]))
        .collect()
}

pub(crate) fn pipe() -> Caps {
    Caps::new(ColorLevel::None, true, None, false)
}

/// A terminal without colour, so that what is captured reads as text.
pub(crate) fn terminal(columns: u16) -> Caps {
    Caps::new(ColorLevel::None, true, Some(columns), true)
}

fn env(vars: &[(&str, &str)]) -> MapEnv {
    vars.iter().copied().collect()
}

const TERMINAL: Probe = Probe {
    terminal: true,
    columns: Some(120),
};
const PIPE: Probe = Probe {
    terminal: false,
    columns: None,
};

fn detected(vars: &[(&str, &str)], choice: ColorChoice, probe: Probe) -> Caps {
    detect::caps(&env(vars), choice, probe, false)
}

#[test]
fn a_terminal_gets_colour_and_a_pipe_does_not() {
    let utf8 = [("LANG", "en_US.UTF-8"), ("TERM", "xterm")];
    assert_eq!(
        detected(&utf8, ColorChoice::Auto, TERMINAL),
        Caps::new(ColorLevel::Ansi16, true, Some(120), true)
    );
    assert_eq!(
        detected(&utf8, ColorChoice::Auto, PIPE),
        Caps::new(ColorLevel::None, true, None, false)
    );
}

#[test]
fn no_color_turns_colour_off_but_leaves_the_terminal_a_terminal() {
    for value in ["1", "0", "true", "anything"] {
        let caps = detected(&[("NO_COLOR", value)], ColorChoice::Auto, TERMINAL);
        assert_eq!(caps.color, ColorLevel::None, "NO_COLOR={value}");
        assert!(caps.tty);
    }
    // Set but empty is unset, as the NO_COLOR convention says.
    let caps = detected(&[("NO_COLOR", "")], ColorChoice::Auto, TERMINAL);
    assert_eq!(caps.color, ColorLevel::Ansi16);
}

#[test]
fn the_color_option_wins_over_the_environment() {
    let never = detected(&[("CLICOLOR_FORCE", "1")], ColorChoice::Never, TERMINAL);
    assert_eq!(never.color, ColorLevel::None);
    let always = detected(&[("NO_COLOR", "1")], ColorChoice::Always, PIPE);
    assert_eq!(always.color, ColorLevel::Ansi16);
    assert!(
        !always.tty,
        "forcing colour does not make a pipe a terminal"
    );
}

#[test]
fn clicolor_force_colours_a_pipe_unless_no_color_is_set() {
    let forced = |vars: &[(&str, &str)]| detected(vars, ColorChoice::Auto, PIPE).color;
    assert_eq!(forced(&[("CLICOLOR_FORCE", "1")]), ColorLevel::Ansi16);
    assert_eq!(forced(&[("CLICOLOR_FORCE", "0")]), ColorLevel::None);
    assert_eq!(forced(&[("CLICOLOR_FORCE", "")]), ColorLevel::None);
    assert_eq!(
        forced(&[("CLICOLOR_FORCE", "1"), ("NO_COLOR", "1")]),
        ColorLevel::None
    );
}

#[test]
fn a_dumb_terminal_takes_no_escape_sequences() {
    let dumb = detected(&[("TERM", "dumb")], ColorChoice::Auto, TERMINAL);
    assert_eq!(dumb.color, ColorLevel::None);
    assert!(!dumb.tty, "no spinner and no cursor movement either");
    assert_eq!(dumb.width, 120);
}

#[test]
fn the_colour_depth_comes_from_the_terminal_description() {
    let depth = |vars: &[(&str, &str)]| detected(vars, ColorChoice::Auto, TERMINAL).color;
    assert_eq!(depth(&[("TERM", "xterm")]), ColorLevel::Ansi16);
    assert_eq!(depth(&[]), ColorLevel::Ansi16);
    assert_eq!(depth(&[("TERM", "xterm-256color")]), ColorLevel::Ansi256);
    assert_eq!(depth(&[("TERM", "xterm-direct")]), ColorLevel::TrueColor);
    assert_eq!(
        depth(&[("TERM", "xterm-256color"), ("COLORTERM", "truecolor")]),
        ColorLevel::TrueColor
    );
    assert_eq!(depth(&[("COLORTERM", "24bit")]), ColorLevel::TrueColor);
}

#[test]
fn the_glyph_set_follows_the_locale() {
    let unicode = |vars: &[(&str, &str)]| detected(vars, ColorChoice::Auto, PIPE).unicode;
    assert!(unicode(&[("LANG", "en_US.UTF-8")]));
    assert!(unicode(&[("LANG", "C.utf8")]));
    assert!(unicode(&[("LC_CTYPE", "fr_FR.UTF-8"), ("LANG", "C")]));
    assert!(!unicode(&[("LANG", "C")]));
    assert!(!unicode(&[]));
    // LC_ALL overrides the others, in both directions.
    assert!(!unicode(&[("LC_ALL", "C"), ("LANG", "en_US.UTF-8")]));
    assert!(unicode(&[("LC_ALL", "en_US.UTF-8"), ("LANG", "C")]));
    // An empty variable is skipped.
    assert!(unicode(&[("LC_ALL", ""), ("LANG", "en_US.UTF-8")]));
}

#[test]
fn windows_terminal_shows_unicode_and_full_colour() {
    let session = env(&[("WT_SESSION", "8b6a3e1c")]);
    let on_windows = detect::caps(&session, ColorChoice::Auto, TERMINAL, true);
    assert_eq!(on_windows.color, ColorLevel::TrueColor);
    assert!(on_windows.unicode);
    // The variable means nothing elsewhere, and a plain console gets ASCII.
    let elsewhere = detect::caps(&session, ColorChoice::Auto, TERMINAL, false);
    assert_eq!(elsewhere.color, ColorLevel::Ansi16);
    assert!(!elsewhere.unicode);
    let console = detect::caps(&env(&[]), ColorChoice::Auto, TERMINAL, true);
    assert!(!console.unicode);
}

#[test]
fn the_width_is_the_terminals_or_columns_or_80() {
    let width = |vars: &[(&str, &str)], probe| detected(vars, ColorChoice::Auto, probe).width;
    assert_eq!(width(&[("COLUMNS", "132")], TERMINAL), 120);
    assert_eq!(width(&[("COLUMNS", "132")], PIPE), 132);
    assert_eq!(width(&[("COLUMNS", "wide")], PIPE), 80);
    assert_eq!(width(&[], PIPE), 80);
    assert_eq!(width(&[("COLUMNS", "5")], PIPE), 20);
    let huge = Probe {
        terminal: true,
        columns: Some(1000),
    };
    assert_eq!(width(&[], huge), 400);
}

#[test]
fn an_automatic_theme_turns_light_on_a_light_background() {
    let resolved =
        |fgbg: &str, configured| detect::theme_mode(&env(&[("COLORFGBG", fgbg)]), configured);
    assert_eq!(resolved("0;15", ThemeMode::Auto), ThemeMode::Light);
    assert_eq!(resolved("0;default;7", ThemeMode::Auto), ThemeMode::Light);
    assert_eq!(resolved("15;0", ThemeMode::Auto), ThemeMode::Auto);
    assert_eq!(resolved("7;8", ThemeMode::Auto), ThemeMode::Auto);
    assert_eq!(resolved("nonsense", ThemeMode::Auto), ThemeMode::Auto);
    // An explicit setting is never second-guessed.
    assert_eq!(resolved("0;15", ThemeMode::Dark), ThemeMode::Dark);
    assert_eq!(resolved("15;0", ThemeMode::Light), ThemeMode::Light);
    assert_eq!(
        detect::theme_mode(&env(&[]), ThemeMode::Auto),
        ThemeMode::Auto
    );
}

#[test]
fn the_color_option_parses_its_three_values() {
    for choice in ColorChoice::ALL {
        assert_eq!(ColorChoice::parse(choice.as_str()), Some(choice));
    }
    assert_eq!(ColorChoice::parse("Always"), None);
    assert_eq!(ColorChoice::parse(""), None);
    assert_eq!(ColorChoice::default(), ColorChoice::Auto);
}

#[test]
fn results_and_diagnostics_go_to_their_own_streams() {
    let capture = Capture::plain();
    let term = capture.term();
    term.out().line("the answer").unwrap();
    term.err()
        .show(&Status::caution("config file missing"))
        .unwrap();
    term.out().blank().unwrap();
    term.out().text("two\nlines").unwrap();
    assert_eq!(capture.out(), "the answer\n\ntwo\nlines\n");
    assert_eq!(capture.err(), "! config file missing\n");
}

#[test]
fn each_stream_is_written_for_what_it_can_show() {
    let colour = Caps::new(ColorLevel::Ansi16, true, Some(80), true);
    let capture = Capture::new(pipe(), colour);
    let term = capture.term();
    term.out().styled(Role::Danger, "failed").unwrap();
    term.err().styled(Role::Danger, "failed").unwrap();
    assert_eq!(capture.out(), "failed\n");
    assert_eq!(capture.err(), "\x1b[31mfailed\x1b[0m\n");
    assert_eq!(term.out().theme().style(Role::Danger), Style::new());
    assert_eq!(
        term.err().theme().style(Role::Danger),
        Style::new().fg(Color::Red)
    );
    assert_eq!(term.err().glyphs().success, "✓");
}

#[test]
fn a_pipe_has_no_width_to_wrap_at_and_a_terminal_has_its_own() {
    let capture = Capture::new(pipe(), terminal(40));
    assert_eq!(capture.term().out().look().width(), usize::MAX);
    assert_eq!(capture.term().err().look().width(), 40);
    assert_eq!(capture.term().err().caps(), terminal(40));
}

#[test]
fn a_fragment_keeps_its_line_breaks_and_adds_none() {
    let capture = Capture::plain();
    let out = capture.term().out();
    out.fragment("first line\nsec").unwrap();
    out.fragment("ond\twith a tab \x1b[31m").unwrap();
    assert_eq!(capture.out(), "first line\nsecond\twith a tab \\u{1b}[31m");
}

#[test]
fn a_fragment_takes_crlf_as_a_line_break() {
    let capture = Capture::plain();
    let out = capture.term().out();
    out.fragment("first line\r\nsecond line\r\n").unwrap();
    assert_eq!(capture.out(), "first line\nsecond line\n");

    // The pair split between two fragments, as a stream may deliver it.
    let capture = Capture::plain();
    let out = capture.term().out();
    out.fragment("first line\r").unwrap();
    assert_eq!(capture.out(), "first line");
    out.fragment("\nsecond").unwrap();
    assert_eq!(capture.out(), "first line\nsecond");

    // A carriage return with no line feed after it is still a control
    // character, wherever the fragments were cut.
    let capture = Capture::plain();
    let out = capture.term().out();
    out.fragment("50%\r").unwrap();
    out.fragment("").unwrap();
    out.fragment("75%\rdone\r\r\n").unwrap();
    assert_eq!(capture.out(), "50%\\r75%\\rdone\\r\n");

    // Each stream holds back its own.
    let capture = Capture::plain();
    capture.term().out().fragment("to stdout\r").unwrap();
    capture.term().err().fragment("\nto stderr").unwrap();
    assert_eq!(capture.err(), "\nto stderr");
}

#[test]
fn a_line_break_inside_one_line_is_shown_not_dropped() {
    let capture = Capture::plain();
    let out = capture.term().out();
    out.line("saved a.txt\nsaved b.txt").unwrap();
    out.line(String::from("one\r\ntwo")).unwrap();
    out.line(Line::from(vec![Span::raw("a "), Span::raw("line")]))
        .unwrap();
    out.line("").unwrap();
    assert_eq!(
        capture.out(),
        "saved a.txt\\nsaved b.txt\none\\ntwo\na line\n\n"
    );
}

#[test]
fn one_line_keeps_the_styles_of_what_it_joins() {
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let mut text = Text::from(vec![
        Line::from(Span::styled("first", Style::new().fg(Color::Red))),
        Line::styled("second", Style::new().add_modifier(Modifier::DIM)),
    ]);
    text.style = bold;
    let line = layout::one_line(text);
    let spans: Vec<(&str, Style)> = line
        .spans
        .iter()
        .map(|span| (span.content.as_ref(), span.style))
        .collect();
    assert_eq!(
        spans,
        [
            ("first", bold.fg(Color::Red)),
            ("\n", Style::new()),
            ("second", bold.add_modifier(Modifier::DIM)),
        ]
    );
    assert_eq!(layout::line_width(&line), "first\\nsecond".len());
}

#[test]
fn raw_bytes_arrive_untouched() {
    let capture = Capture::plain();
    let bytes = b"\x1b[32mgreen\x1b[0m\r\n\xff\x00";
    capture.term().out().raw_bytes(bytes).unwrap();
    assert_eq!(*capture.out.lock().unwrap(), bytes);
}

#[test]
fn a_printed_line_appears_above_a_pinned_one() {
    let capture = Capture::new(pipe(), terminal(80));
    let err = capture.term().err();
    let pin = err.pin().expect("stderr is a terminal");
    err.set_pin(pin, &"working".into());
    assert_eq!(rendered(&capture.err()), ["working"]);

    err.line("step 1 done").unwrap();
    err.line("step 2 done").unwrap();
    assert_eq!(
        rendered(&capture.err()),
        ["step 1 done", "step 2 done", "working"]
    );

    err.unpin(pin);
    assert_eq!(rendered(&capture.err()), ["step 1 done", "step 2 done", ""]);
}

#[test]
fn output_to_a_pipe_leaves_the_pinned_line_alone() {
    let capture = Capture::new(pipe(), terminal(80));
    let term = capture.term();
    let pin = term.err().pin().expect("stderr is a terminal");
    term.err().set_pin(pin, &"working".into());
    let drawn = capture.err();
    term.out().line("a result").unwrap();
    assert_eq!(capture.out(), "a result\n");
    assert_eq!(
        capture.err(),
        drawn,
        "stderr was redrawn for a line it never saw"
    );
}

#[test]
fn a_pinned_line_waits_while_a_line_is_unfinished() {
    let both = terminal(80);
    let capture = Capture::new(both, both);
    let term = capture.term();
    let pin = term.err().pin().expect("stderr is a terminal");
    term.err().set_pin(pin, &"working".into());
    let before = capture.err();

    // Drawing the pinned line now would cut "partial" in two.
    term.out().fragment("partial").unwrap();
    term.err().set_pin(pin, &"still working".into());
    assert_eq!(capture.err(), format!("{before}\r\x1b[2K"));

    term.out().fragment(" answer\n").unwrap();
    assert!(capture.err().ends_with("\rstill working\x1b[K\x1b[J"));
    assert_eq!(capture.out(), "partial answer\n");
}

#[test]
fn the_newest_pin_is_shown_and_the_older_one_returns() {
    let capture = Capture::new(pipe(), terminal(80));
    let err = capture.term().err();
    let spinner = err.pin().expect("stderr is a terminal");
    err.set_pin(spinner, &"thinking".into());
    let mut live = err.live();
    live.update(&"a streamed\nanswer".into());
    assert_eq!(rendered(&capture.err()), ["a streamed", "answer"]);
    live.update(&"a streamed answer,\nnow longer\nby a line".into());
    assert_eq!(
        rendered(&capture.err()),
        ["a streamed answer,", "now longer", "by a line"]
    );
    drop(live);
    assert_eq!(rendered(&capture.err()), ["thinking"]);
}

#[test]
fn a_live_block_is_cut_to_what_the_terminal_can_redraw() {
    let capture = Capture::new(terminal(20), pipe());
    let out = capture.term().out();
    let mut live = out.live();
    let tall: Vec<String> = (1..=40).map(|n| format!("line {n}")).collect();
    live.update(&tall.join("\n").into());
    // 24 rows: the last 23 lines fit under whatever is above.
    let shown = rendered(&capture.out());
    assert_eq!(shown.len(), 23);
    assert_eq!(shown.first().map(String::as_str), Some("line 18"));
    assert_eq!(shown.last().map(String::as_str), Some("line 40"));

    // A line is cut one column short of the edge, the last line, where the
    // cursor waits, three: see `Term::pin_last_line_room`.
    live.update(&"a line that is far too long for twenty columns".into());
    assert_eq!(rendered(&capture.out()), ["a line that is f…"]);
    live.update(&"a line that is far too long for twenty columns\nand so is the last one".into());
    assert_eq!(
        rendered(&capture.out()),
        ["a line that is far…", "and so is the la…"]
    );
    live.clear();
    assert_eq!(rendered(&capture.out()), [""]);
}

#[test]
fn a_live_block_draws_nothing_on_a_pipe() {
    let capture = Capture::plain();
    let mut live = capture.term().out().live();
    live.update(&"half an answer".into());
    drop(live);
    assert_eq!(capture.out(), "");
}

#[test]
fn a_pinned_line_keeps_its_style() {
    let colour = Caps::new(ColorLevel::Ansi16, true, Some(80), true);
    let capture = Capture::new(pipe(), colour);
    let err = capture.term().err();
    let mut live = err.live();
    let mut text = Text::raw("dim tail");
    text.style = Style::new().add_modifier(Modifier::DIM);
    live.update(&text);
    assert!(capture.err().contains("\x1b[2mdim tail\x1b[0m"));
}

/// A question that takes any key. `on_key` runs for each one and says
/// whether that was the answer.
struct Question<F>(F);

impl<F: FnMut() -> bool> Interaction for Question<F> {
    type Output = Result<(), Dismissed>;

    fn frame(&mut self, _look: &Look, _rows: usize) -> Frame {
        Frame {
            lines: vec![Line::raw("the question"), Line::raw("its keys")],
            caret: None,
        }
    }

    fn on_input(&mut self, _input: Input) -> Option<Self::Output> {
        (self.0)().then_some(Ok(()))
    }

    fn dismissed(&self, why: Dismissed) -> Self::Output {
        Err(why)
    }

    fn record(&self, output: &Self::Output, _look: &Look) -> Line<'static> {
        Line::raw(match output {
            Ok(()) => "answered",
            Err(_) => "not answered",
        })
    }
}

fn two_keys() -> Capture {
    Capture::with_keys(
        pipe(),
        terminal(80),
        [KeyCode::Char('x'), KeyCode::Char('y')],
    )
}

#[test]
fn a_line_printed_while_a_question_waits_appears_above_it() {
    let capture = two_keys();
    let term = capture.term();
    let mut keys = 0;
    let output = term.interact(&mut Question(|| {
        keys += 1;
        if keys == 1 {
            // As a hook's failure reported from another thread would be.
            term.err().line("hook pre_command failed").unwrap();
        }
        keys == 2
    }));
    assert_eq!(output, Ok(()));
    let states = screens(&capture.err());
    assert_eq!(states[0], ["the question", "its keys"]);
    assert!(
        states.contains(&vec![
            "hook pre_command failed".to_owned(),
            "the question".to_owned(),
            "its keys".to_owned(),
        ]),
        "{states:?}"
    );
    assert_eq!(
        rendered(&capture.err()),
        ["hook pre_command failed", "answered", ""]
    );
}

#[test]
fn a_question_is_not_hidden_by_an_unfinished_line_or_a_newer_spinner() {
    let capture = two_keys();
    let term = capture.term();
    let mut keys = 0;
    let output = term.interact(&mut Question(|| {
        keys += 1;
        if keys == 1 {
            term.err().fragment("half a line").unwrap();
            let spinner = term.err().pin().expect("stderr is a terminal");
            term.err().set_pin(spinner, &"working".into());
            let shown = rendered(&capture.err());
            assert_eq!(shown, ["half a line", "the question", "its keys"]);
            // The spinner had nothing of its own to draw.
            let before = capture.err();
            term.err().set_pin(spinner, &"still working".into());
            assert_eq!(capture.err(), before);
            term.err().unpin(spinner);
        }
        keys == 2
    }));
    assert_eq!(output, Ok(()));
    assert_eq!(rendered(&capture.err()), ["half a line", "answered", ""]);
}

#[test]
fn a_frame_is_erased_row_by_row() {
    let capture = Capture::with_keys(pipe(), terminal(80), [KeyCode::Char('y')]);
    assert_eq!(capture.term().interact(&mut Question(|| true)), Ok(()));
    let written = capture.err();
    // Up to the first row, each row cleared on its own, and back up. Erasing
    // to the end of the screen from the top-left corner would make tmux
    // keep the frame in its scrollback.
    assert!(
        written.ends_with("\x1b[1A\r\x1b[2K\x1b[1B\x1b[2K\x1b[1Aanswered\n"),
        "{written:?}"
    );
    assert_eq!(written.matches("\x1b[J").count(), 1, "{written:?}");
}

#[test]
fn what_is_printed_in_raw_mode_still_starts_at_the_left_edge() {
    let capture = Capture::new(pipe(), terminal(80));
    let term = capture.term();
    term.screen().set_raw(true);
    term.err().text("one\ntwo").unwrap();
    term.err().raw_bytes(b"three\r\nfour\n").unwrap();
    assert_eq!(capture.err(), "one\r\ntwo\r\nthree\r\nfour\r\n");
    // A pipe has no carriage to return.
    term.out().line("to a file").unwrap();
    assert_eq!(capture.out(), "to a file\n");
    term.screen().set_raw(false);
    term.err().line("five").unwrap();
    assert!(capture.err().ends_with("four\r\nfive\n"));
}

#[test]
fn a_waiting_prompt_can_be_interrupted_from_elsewhere() {
    let capture = two_keys();
    let term = capture.term();
    let mut keys = 0;
    let output = term.interact(&mut Question(|| {
        keys += 1;
        // What a signal handler on another thread would call.
        term.interrupt();
        false
    }));
    assert_eq!(output, Err(Dismissed::Interrupted));
    assert_eq!(keys, 1, "the second key was still read");
    assert_eq!(rendered(&capture.err()), ["not answered", ""]);

    // An interruption is for the prompt that was open, not the next one.
    let capture = two_keys();
    capture.term().interrupt();
    assert_eq!(capture.term().interact(&mut Question(|| true)), Ok(()));
}

#[test]
fn a_frame_taller_than_the_terminal_shows_its_last_rows() {
    struct Tall;
    impl Interaction for Tall {
        type Output = ();
        fn frame(&mut self, _look: &Look, _rows: usize) -> Frame {
            Frame {
                lines: (1..=40).map(|n| Line::raw(format!("row {n}"))).collect(),
                caret: Some((39, 2)),
            }
        }
        fn on_input(&mut self, _input: Input) -> Option<()> {
            Some(())
        }
        fn dismissed(&self, _why: Dismissed) {}
        fn record(&self, _output: &(), _look: &Look) -> Line<'static> {
            Line::raw("done")
        }
    }
    let capture = Capture::with_keys(pipe(), terminal(80), [KeyCode::Enter]);
    capture.term().interact(&mut Tall);
    // 24 rows: 23 of the frame fit under what is above it.
    let frame = &screens(&capture.err())[0];
    assert_eq!(frame.len(), 23);
    assert_eq!(frame[0], "row 18");
    assert_eq!(frame[22], "row 40");
    assert_eq!(rendered(&capture.err()), ["done", ""]);
}

#[test]
fn the_windows_console_types_characters_with_altgr() {
    let alt_gr = KeyModifiers::CONTROL | KeyModifiers::ALT;
    let at = KeyEvent::new(KeyCode::Char('@'), alt_gr);
    assert_eq!(typed_char_on(&at, true), Some('@'));
    let brace = KeyEvent::new(KeyCode::Char('{'), alt_gr | KeyModifiers::SHIFT);
    assert_eq!(typed_char_on(&brace, true), Some('{'));
    // Elsewhere a terminal sends the character itself, and Ctrl with Alt
    // is a shortcut like any other.
    assert_eq!(typed_char_on(&at, false), None);

    for windows in [true, false] {
        let typed = |code, modifiers| typed_char_on(&KeyEvent::new(code, modifiers), windows);
        assert_eq!(typed(KeyCode::Char('a'), KeyModifiers::NONE), Some('a'));
        assert_eq!(typed(KeyCode::Char('A'), KeyModifiers::SHIFT), Some('A'));
        assert_eq!(typed(KeyCode::Char('a'), KeyModifiers::CONTROL), None);
        assert_eq!(typed(KeyCode::Char('a'), KeyModifiers::ALT), None);
        assert_eq!(typed(KeyCode::Enter, KeyModifiers::NONE), None);
    }
    assert!(is_interrupt(&KeyEvent::new(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL
    )));
    assert!(!is_interrupt(&KeyEvent::new(KeyCode::Char('c'), alt_gr)));
    assert!(!is_interrupt(&KeyCode::Char('c').into()));
}

#[test]
fn a_dumb_terminal_is_asked_on_a_plain_line() {
    let line = |keys: &[KeyCode]| {
        let capture = Capture::dumb(keys.iter().map(|&key| Event::Key(key.into())));
        assert!(capture.term().can_prompt());
        assert!(!capture.term().is_interactive());
        let answer = ChoicePrompt::new("Run it?").ask(capture.term());
        (answer.is_yes(), capture.err())
    };
    // The terminal itself echoes `y` and the line break after it; neither
    // is in what the program wrote. No escape sequence is.
    assert_eq!(
        line(&[KeyCode::Char('y'), KeyCode::Enter]),
        (
            true,
            "  Run it?  [y] yes  [N] no   Run it?  yes\n".to_owned()
        )
    );
    // The first key of the line is the answer; the rest of it is dropped.
    let typed_out = [KeyCode::Char('y'), KeyCode::Char('e'), KeyCode::Char('s')];
    assert!(line(&[typed_out.as_slice(), &[KeyCode::Enter]].concat()).0);
    assert_eq!(
        line(&[KeyCode::Enter]),
        (
            false,
            "  Run it?  [y] yes  [N] no   Run it?  no\n".to_owned()
        )
    );
    assert_eq!(
        line(&[KeyCode::Char('x'), KeyCode::Enter]).1,
        "  Run it?  [y] yes  [N] no   Run it?  no (unrecognised key)\n"
    );
    // The terminal went away before a line came: the record starts its own.
    assert_eq!(
        line(&[]),
        (
            false,
            "  Run it?  [y] yes  [N] no \n  Run it?  no (no answer)\n".to_owned()
        )
    );
}

#[test]
fn a_dumb_terminal_cannot_show_a_list_or_an_input_line() {
    let capture = Capture::dumb([Event::Key(KeyCode::Enter.into())]);
    let picked = Select::new("Provider")
        .item("openai", "")
        .pick(capture.term());
    assert_eq!(picked, Err(Dismissed::DumbTerminal));
    assert_eq!(
        capture.err(),
        "  Provider  this terminal cannot redraw (TERM=dumb)\n"
    );
    assert_eq!(
        TextInput::new("Session name").read(capture.term()),
        Err(Dismissed::DumbTerminal)
    );
}

#[test]
fn a_capture_without_keys_cannot_prompt() {
    let silent = Capture::new(pipe(), terminal(80));
    assert!(!silent.term().can_prompt());
    assert!(!silent.term().is_interactive());
    assert!(!silent.term().stdin_is_terminal());

    let keyed = Capture::with_keys(pipe(), terminal(80), [KeyCode::Enter]);
    assert!(keyed.term().can_prompt());
    assert!(keyed.term().is_interactive());
    assert!(keyed.term().stdin_is_terminal());

    // stdin carries data and the answer comes from the controlling terminal.
    let piped = Capture::with_terminal_keys(pipe(), terminal(80), [KeyCode::Char('y')]);
    assert!(piped.term().can_prompt());
    assert!(!piped.term().stdin_is_terminal());
    assert!(!piped.term().is_interactive());
    assert!(ChoicePrompt::new("Run it?").ask(piped.term()).is_yes());

    // Keys are no use when the question cannot be shown.
    let unseen = Capture::with_keys(pipe(), pipe(), [KeyCode::Enter]);
    assert!(!unseen.term().can_prompt());
    assert!(!unseen.term().is_interactive());
}

#[test]
fn a_dismissal_explains_itself() {
    assert_eq!(Dismissed::Escaped.to_string(), "cancelled");
    assert_eq!(Dismissed::Interrupted.to_string(), "interrupted");
    assert_eq!(Dismissed::EndOfInput.to_string(), "no answer");
    assert_eq!(Dismissed::NoTerminal.to_string(), "no terminal to ask on");
    assert_eq!(
        Dismissed::DumbTerminal.to_string(),
        "this terminal cannot redraw (TERM=dumb)"
    );
    assert!(Dismissed::DumbTerminal.hint().is_some());
    assert_eq!(Dismissed::Interrupted.exit_code(), 130);
    assert_eq!(Dismissed::Escaped.exit_code(), 1);
    assert!(Dismissed::NoTerminal.hint().is_some());
    assert_eq!(Dismissed::Escaped.hint(), None);
}
