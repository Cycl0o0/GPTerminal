use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};

use super::*;

fn terminal(color: ColorLevel) -> Caps {
    Caps::new(color, true, Some(80), true)
}

fn pipe(color: ColorLevel) -> Caps {
    Caps::new(color, true, None, false)
}

fn styled(text: &str, style: Style) -> Line<'_> {
    Line::from(Span::styled(text, style))
}

fn fg(color: Color, level: ColorLevel) -> String {
    line_to_ansi(&styled("x", Style::new().fg(color)), &terminal(level))
}

#[test]
fn a_pipe_gets_no_escape_sequences() {
    let loud = Style::new()
        .fg(Color::Red)
        .bg(Color::Blue)
        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    assert_eq!(
        line_to_ansi(&styled("failed", loud), &pipe(ColorLevel::None)),
        "failed"
    );
}

#[test]
fn a_terminal_without_colour_keeps_bold_dim_and_underline() {
    let caps = terminal(ColorLevel::None);
    let style = Style::new().fg(Color::Red).add_modifier(Modifier::BOLD);
    assert_eq!(
        line_to_ansi(&styled("error:", style), &caps),
        "\x1b[1merror:\x1b[0m"
    );
    assert_eq!(
        line_to_ansi(&styled("x", Style::new().fg(Color::Red)), &caps),
        "x"
    );
    let all = Modifier::DIM | Modifier::ITALIC | Modifier::UNDERLINED | Modifier::REVERSED;
    assert_eq!(
        line_to_ansi(&styled("x", Style::new().add_modifier(all)), &caps),
        "\x1b[2;3;4;7mx\x1b[0m"
    );
}

#[test]
fn colour_forced_on_a_pipe_is_written() {
    let style = Style::new().fg(Color::Green).add_modifier(Modifier::BOLD);
    assert_eq!(
        line_to_ansi(&styled("ok", style), &pipe(ColorLevel::Ansi16)),
        "\x1b[1;32mok\x1b[0m"
    );
}

#[test]
fn palette_colours_use_the_sixteen_colour_codes_at_every_level() {
    for level in [
        ColorLevel::Ansi16,
        ColorLevel::Ansi256,
        ColorLevel::TrueColor,
    ] {
        assert_eq!(fg(Color::Cyan, level), "\x1b[36mx\x1b[0m");
        assert_eq!(fg(Color::Gray, level), "\x1b[37mx\x1b[0m");
        assert_eq!(fg(Color::DarkGray, level), "\x1b[90mx\x1b[0m");
        assert_eq!(fg(Color::White, level), "\x1b[97mx\x1b[0m");
        assert_eq!(fg(Color::Indexed(1), level), "\x1b[31mx\x1b[0m");
        assert_eq!(fg(Color::Indexed(12), level), "\x1b[94mx\x1b[0m");
        assert_eq!(fg(Color::Reset, level), "\x1b[39mx\x1b[0m");
    }
}

#[test]
fn a_background_uses_the_background_codes() {
    let caps = terminal(ColorLevel::TrueColor);
    let on = |color| line_to_ansi(&styled("x", Style::new().bg(color)), &caps);
    assert_eq!(on(Color::Red), "\x1b[41mx\x1b[0m");
    assert_eq!(on(Color::LightRed), "\x1b[101mx\x1b[0m");
    assert_eq!(on(Color::Indexed(200)), "\x1b[48;5;200mx\x1b[0m");
    assert_eq!(on(Color::Rgb(1, 2, 3)), "\x1b[48;2;1;2;3mx\x1b[0m");
    assert_eq!(on(Color::Reset), "\x1b[49mx\x1b[0m");
}

#[test]
fn a_colour_the_stream_cannot_show_becomes_the_nearest_it_can() {
    let orange = Color::Rgb(255, 135, 0);
    assert_eq!(
        fg(orange, ColorLevel::TrueColor),
        "\x1b[38;2;255;135;0mx\x1b[0m"
    );
    // 208 is the cube entry (255, 135, 0).
    assert_eq!(fg(orange, ColorLevel::Ansi256), "\x1b[38;5;208mx\x1b[0m");
    // Nearest of the sixteen is yellow.
    assert_eq!(fg(orange, ColorLevel::Ansi16), "\x1b[33mx\x1b[0m");

    assert_eq!(
        fg(Color::Indexed(208), ColorLevel::TrueColor),
        "\x1b[38;5;208mx\x1b[0m"
    );
    assert_eq!(
        fg(Color::Indexed(208), ColorLevel::Ansi16),
        "\x1b[33mx\x1b[0m"
    );
    // A mid grey lands on the grey ramp, not on a tinted cube entry.
    assert_eq!(
        fg(Color::Rgb(128, 128, 128), ColorLevel::Ansi256),
        "\x1b[38;5;244mx\x1b[0m"
    );
    assert_eq!(
        fg(Color::Rgb(250, 10, 10), ColorLevel::Ansi16),
        "\x1b[91mx\x1b[0m"
    );
    assert_eq!(
        fg(Color::Rgb(0, 0, 0), ColorLevel::Ansi16),
        "\x1b[30mx\x1b[0m"
    );
}

#[test]
fn neighbouring_spans_with_one_style_share_one_sequence() {
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let line = Line::from(vec![
        Span::styled("a", bold),
        Span::styled("b", bold),
        Span::raw(" c "),
        Span::styled("", Style::new().fg(Color::Red)),
        Span::styled("d", Style::new().fg(Color::Red)),
    ]);
    assert_eq!(
        line_to_ansi(&line, &terminal(ColorLevel::Ansi16)),
        "\x1b[1mab\x1b[0m c \x1b[31md\x1b[0m"
    );
}

#[test]
fn the_styles_of_text_line_and_span_stack() {
    let mut line = Line::from(vec![
        Span::raw("plain "),
        Span::styled("red", Style::new().fg(Color::Red)),
    ]);
    line.style = Style::new().add_modifier(Modifier::BOLD);
    let mut text = Text::from(vec![line, Line::raw("second")]);
    text.style = Style::new().fg(Color::Blue);
    assert_eq!(
        text_to_ansi(&text, &terminal(ColorLevel::Ansi16)),
        [
            "\x1b[1;34mplain \x1b[0m\x1b[1;31mred\x1b[0m",
            "\x1b[34msecond\x1b[0m"
        ]
    );
    assert!(text_to_ansi(&Text::default(), &terminal(ColorLevel::Ansi16)).is_empty());
}

#[test]
fn a_span_can_switch_a_modifier_off() {
    let mut line = Line::from(vec![
        Span::raw("bold "),
        Span::styled("not", Style::new().remove_modifier(Modifier::BOLD)),
    ]);
    line.style = Style::new().add_modifier(Modifier::BOLD);
    assert_eq!(
        line_to_ansi(&line, &terminal(ColorLevel::None)),
        "\x1b[1mbold \x1b[0mnot"
    );
}

#[test]
fn control_characters_in_text_never_reach_the_terminal() {
    let caps = terminal(ColorLevel::Ansi16);
    // Erase the line and write another command over the one being shown.
    let forged = "ls\x1b[2K\rrm -rf ~";
    let written = line_to_ansi(&Line::raw(forged), &caps);
    assert_eq!(written, "ls\\u{1b}[2K\\rrm -rf ~");
    assert!(!written.contains(['\x1b', '\r']));

    for hazard in [
        "\x07", "\x08", "\x0c", "\x7f", "\u{9b}", "\u{90}", "\n", "\0",
    ] {
        let written = line_to_ansi(&Line::raw(format!("a{hazard}b")), &caps);
        assert!(!written.contains(hazard), "{hazard:?} was written raw");
        assert!(written.starts_with('a') && written.ends_with('b'));
    }
}

#[test]
fn characters_that_reorder_text_are_shown_as_escapes() {
    // With the override the two halves would swap places on screen.
    let reordered = "safe \u{202e}tac/ mr";
    assert_eq!(visible(reordered), "safe \\u{202e}tac/ mr");
    for bidi in ['\u{202a}', '\u{202d}', '\u{2066}', '\u{2069}'] {
        assert!(!visible(&format!("a{bidi}b")).contains(bidi));
    }
    // Text in a right-to-left script is not touched.
    assert_eq!(visible("שלום עולם"), "שלום עולם");
}

#[test]
fn a_tab_is_printed_but_measured_as_an_escape() {
    let caps = pipe(ColorLevel::None);
    assert_eq!(line_to_ansi(&Line::raw("a\tb"), &caps), "a\tb");
    assert_eq!(visible("a\tb"), "a\\tb");
    assert_eq!(printable("a\tb\x1b"), "a\tb\\u{1b}");
}

#[test]
fn clean_text_is_not_copied() {
    assert!(matches!(visible("naïve 日本語 ✓"), Cow::Borrowed(_)));
    assert!(matches!(visible("a\x1bb"), Cow::Owned(_)));
}
