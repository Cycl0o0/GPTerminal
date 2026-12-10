use ratatui::style::{Color, Modifier};

use super::*;

fn text_of(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

fn rows(lines: &[Line<'_>]) -> Vec<String> {
    lines.iter().map(text_of).collect()
}

fn span_style(line: &Line<'_>, content: &str) -> Style {
    line.spans
        .iter()
        .find(|span| span.content == content)
        .unwrap_or_else(|| panic!("no span {content:?} in {line:?}"))
        .style
}

fn bold() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}

fn wrap_plain(text: &str, width: usize, breaks: Breaks) -> Vec<String> {
    rows(&wrap(&[Span::raw(text)], width, breaks))
}

#[test]
fn width_counts_columns_not_characters() {
    assert_eq!(width("naïve"), 5);
    assert_eq!(width("nai\u{308}ve"), 5);
    assert_eq!(width("日本語"), 6);
    assert_eq!(width("👨‍👩‍👧"), 2);
    assert_eq!(width("🇫🇷"), 2);
}

#[test]
fn words_move_to_the_next_row_whole() {
    assert_eq!(
        wrap_plain("the quick brown fox jumps", 10, Breaks::Words),
        ["the quick", "brown fox", "jumps"]
    );
}

#[test]
fn no_row_is_wider_than_the_width() {
    let text =
        "Wrapping 日本語のテキスト with emoji 👨‍👩‍👧 and a-very-long-unbroken-token/like/a/path.rs";
    for width in 2..40 {
        for breaks in [Breaks::Words, Breaks::Anywhere] {
            for row in wrap_plain(text, width, breaks) {
                assert!(
                    super::width(&row) <= width,
                    "{row:?} is wider than {width} ({breaks:?})"
                );
            }
        }
    }
}

#[test]
fn nothing_but_the_spaces_at_a_break_is_lost() {
    let text = "alpha beta  gamma 日本語のテキスト delta-epsilon-zeta";
    for width in 1..30 {
        let joined: String = wrap_plain(text, width, Breaks::Words).concat();
        assert_eq!(
            joined.replace(' ', ""),
            text.replace(' ', ""),
            "width {width}"
        );
        let exact: String = wrap_plain(text, width, Breaks::Anywhere).concat();
        assert_eq!(exact, text, "width {width}");
    }
}

#[test]
fn rows_do_not_start_or_end_with_the_space_they_broke_at() {
    for row in wrap_plain("one   two   three   four", 7, Breaks::Words) {
        assert_eq!(row.trim(), row);
    }
}

#[test]
fn spaces_after_the_last_word_do_not_open_another_row() {
    assert_eq!(wrap_plain("abc def   ", 3, Breaks::Words), ["abc", "def"]);
}

#[test]
fn a_word_longer_than_the_width_is_split() {
    assert_eq!(
        wrap_plain("see https://example.com/a/b", 9, Breaks::Words),
        ["see", "https://e", "xample.co", "m/a/b"]
    );
}

#[test]
fn text_without_spaces_breaks_between_wide_characters() {
    assert_eq!(
        wrap_plain("日本語のテキスト", 6, Breaks::Words),
        ["日本語", "のテキ", "スト"]
    );
}

#[test]
fn closing_punctuation_stays_with_the_text_it_closes() {
    // Breaking by width alone would start the second row with the full stop.
    assert_eq!(
        wrap_plain("日本語。次の文", 6, Breaks::Words),
        ["日本", "語。次", "の文"]
    );
    assert_eq!(
        wrap_plain("あ「引用」です", 4, Breaks::Words),
        ["あ", "「引", "用」", "です"]
    );
}

#[test]
fn joined_emoji_and_flags_are_never_split() {
    let family = "👨‍👩‍👧";
    assert_eq!(
        wrap_plain(&format!("{family}{family}{family}"), 3, Breaks::Anywhere),
        [family, family, family]
    );
    assert_eq!(
        wrap_plain("🇫🇷🇯🇵🇧🇷", 2, Breaks::Anywhere),
        ["🇫🇷", "🇯🇵", "🇧🇷"]
    );
    assert_eq!(
        wrap_plain("e\u{301}e\u{301}", 1, Breaks::Anywhere),
        ["e\u{301}", "e\u{301}"]
    );
}

#[test]
fn a_character_wider_than_the_width_still_gets_a_row() {
    assert_eq!(wrap_plain("日本", 1, Breaks::Words), ["日", "本"]);
    assert_eq!(wrap_plain("ab", 0, Breaks::Anywhere), ["a", "b"]);
}

#[test]
fn a_line_feed_forces_a_new_row() {
    assert_eq!(
        wrap_plain("first\nsecond line", 20, Breaks::Words),
        ["first", "second line"]
    );
    assert_eq!(wrap_plain("a\n\nb", 20, Breaks::Words), ["a", "", "b"]);
}

#[test]
fn the_spaces_around_a_forced_break_go_with_it_in_prose_only() {
    assert_eq!(wrap_plain("one \n two", 20, Breaks::Words), ["one", "two"]);
    assert_eq!(
        wrap_plain("one \n two", 20, Breaks::Anywhere),
        ["one ", " two"]
    );
}

#[test]
fn empty_input_is_one_empty_row() {
    assert_eq!(wrap(&[], 10, Breaks::Words), [Line::default()]);
}

#[test]
fn code_keeps_its_spaces() {
    assert_eq!(
        wrap_plain("    let x = 1;", 8, Breaks::Anywhere),
        ["    let ", "x = 1;"]
    );
}

#[test]
fn styles_survive_a_break_inside_a_span() {
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let rows = wrap(
        &[Span::raw("plain "), Span::styled("bold words here", bold)],
        11,
        Breaks::Words,
    );
    assert_eq!(
        rows,
        [
            Line::from(vec![Span::raw("plain "), Span::styled("bold", bold)]),
            Line::from(vec![Span::styled("words here", bold)]),
        ]
    );
}

#[test]
fn escape_sequences_are_spelled_out_not_sent() {
    assert_eq!(visible("a\u{1b}[31mb\u{7}", 0), "a\\u{1b}[31mb\\u{7}");
    assert_eq!(visible("x\u{7f}\u{9b}\r", 0), "x\\u{7f}\\u{9b}\\r");
}

#[test]
fn bidirectional_overrides_are_shown() {
    assert_eq!(visible("if admin\u{202e} {", 0), "if admin\\u{202e} {");
    assert_eq!(visible("a\u{2066}b\u{2069}", 0), "a\\u{2066}b\\u{2069}");
    // A line or paragraph separator would end the row on some terminals.
    assert_eq!(visible("a\u{2028}b\u{2029}", 0), "a\\u{2028}b\\u{2029}");
}

#[test]
fn tabs_reach_the_next_stop_from_the_given_column() {
    assert_eq!(visible("\tx", 0), "    x");
    assert_eq!(visible("ab\tx", 0), "ab  x");
    assert_eq!(visible("\tx", 3), " x");
    assert_eq!(visible("日\tx", 0), "日  x");
}

#[test]
fn clean_text_is_not_copied() {
    assert!(matches!(visible("plain 日本語 text", 0), Cow::Borrowed(_)));
}

#[test]
fn widths_are_counted_in_terminal_columns() {
    assert_eq!(line_width(&Line::raw("naïve")), 5);
    assert_eq!(line_width(&Line::raw("日本語")), 6);
    assert_eq!(line_width(&Line::raw("e\u{301}")), 1);
    // A control character is measured as the escape it is shown as.
    assert_eq!(line_width(&Line::raw("a\x1bb")), "a\\u{1b}b".len());
    assert_eq!(line_width(&Line::raw("a\tb")), 4);
    let spans = Line::from(vec![Span::raw("ab"), Span::styled("日", bold())]);
    assert_eq!(line_width(&spans), 4);
}

#[test]
fn a_line_that_fits_is_not_truncated() {
    let line = Line::from(vec![Span::raw("saved "), Span::styled("3 files", bold())]);
    assert_eq!(truncate(&line, 13, "…"), line);
    assert_eq!(text_of(&truncate(&line, 12, "…")), "saved 3 fil…");
}

#[test]
fn truncation_never_splits_a_character() {
    // A wide character that does not fit whole is left out.
    assert_eq!(text_of(&truncate(&Line::raw("日本語"), 4, "…")), "日…");
    assert_eq!(text_of(&truncate(&Line::raw("日本語"), 5, "…")), "日本…");
    // A combining accent stays on its letter.
    let accented = "cafe\u{301} au lait";
    assert_eq!(
        text_of(&truncate(&Line::raw(accented), 5, "…")),
        "cafe\u{301}…"
    );
    for width in 0..20 {
        let cut = truncate(&Line::raw("日本語 naïve cafe\u{301}"), width, "…");
        assert!(line_width(&cut) <= width, "{width}: {cut:?}");
    }
}

#[test]
fn truncation_keeps_styles_and_drops_a_dangling_space() {
    let red = Style::new().fg(Color::Red);
    let line = Line::from(vec![Span::styled("alpha ", red), Span::raw("beta gamma")]);
    let cut = truncate(&line, 7, "...");
    assert_eq!(text_of(&cut), "alph...");
    assert!(cut.spans.iter().all(|span| span.style == red));
    // "alpha " would end in a space before the ellipsis.
    assert_eq!(text_of(&truncate(&line, 9, "...")), "alpha...");
    // Too narrow even for the ellipsis: just the characters that fit.
    assert_eq!(text_of(&truncate(&line, 2, "...")), "al");
}

#[test]
fn padding_fills_to_the_width_and_never_cuts() {
    assert_eq!(text_of(&pad(Line::raw("ab"), 5)), "ab   ");
    assert_eq!(text_of(&pad(Line::raw("日本"), 5)), "日本 ");
    assert_eq!(text_of(&pad(Line::raw("abcdef"), 3)), "abcdef");
}

#[test]
fn wrapping_breaks_at_spaces_and_indents_what_follows() {
    let line = Line::raw("the quick brown fox jumps");
    assert_eq!(
        rows(&wrap_line(&line, 10, 0, Breaks::Words)),
        ["the quick", "brown fox", "jumps"]
    );
    assert_eq!(
        rows(&wrap_line(&line, 12, 2, Breaks::Words)),
        ["the quick", "  brown fox", "  jumps"]
    );
    assert_eq!(
        rows(&wrap_line(&line, 80, 4, Breaks::Words)),
        ["the quick brown fox jumps"]
    );
    // The indentation a line starts with is content, not a place to break.
    assert_eq!(
        rows(&wrap_line(
            &Line::raw("  hint: run the setup"),
            14,
            4,
            Breaks::Words
        )),
        ["  hint: run", "    the setup"]
    );
}

#[test]
fn a_word_longer_than_the_row_is_broken() {
    assert_eq!(
        rows(&wrap_line(
            &Line::raw("see /a/very/long/path now"),
            8,
            0,
            Breaks::Words
        )),
        ["see", "/a/very/", "long/pat", "h now"]
    );
    assert_eq!(
        rows(&wrap_line(&Line::raw("日本語日本語"), 5, 0, Breaks::Words)),
        ["日本", "語日", "本語"]
    );
}

#[test]
fn a_word_too_long_for_the_indented_rows_is_split_where_it_stands() {
    // Ten columns, then six beside the indent: the word cannot move down
    // whole, so the first row is filled.
    assert_eq!(
        rows(&wrap_line(
            &Line::raw("ab cdefghijkl"),
            10,
            4,
            Breaks::Words
        )),
        ["ab cdefghi", "    jkl"]
    );
}

#[test]
fn wrapping_keeps_each_span_in_its_style() {
    let red = Style::new().fg(Color::Red);
    let line = Line::from(vec![
        Span::styled("error:", red),
        Span::raw(" the model "),
        Span::styled("was not found", bold()),
    ]);
    let wrapped = wrap_line(&line, 16, 2, Breaks::Words);
    assert_eq!(rows(&wrapped), ["error: the model", "  was not found"]);
    assert_eq!(span_style(&wrapped[0], "error:"), red);
    assert_eq!(span_style(&wrapped[1], "was not found"), bold());
}

#[test]
fn no_wrapped_row_is_wider_than_asked() {
    let line = Line::raw("  日本語 and a_rather_long_identifier, then cafe\u{301}s; done");
    for width in 6..40 {
        for hang in [0, 2, 8] {
            for row in wrap_line(&line, width, hang, Breaks::Words) {
                assert!(line_width(&row) <= width, "{width}/{hang}: {row:?}");
            }
            for row in wrap_line(&line, width, hang, Breaks::Anywhere) {
                assert!(line_width(&row) <= width, "{width}/{hang}: {row:?}");
            }
        }
    }
}

#[test]
fn chopping_keeps_every_character() {
    let command = "echo  two-spaces   three --flag=a_value_with_no_break_at_all";
    let chopped = wrap_line(&Line::raw(command), 12, 4, Breaks::Anywhere);
    assert!(chopped.len() > 4);
    let rejoined: String = chopped
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let text = text_of(row);
            if index == 0 {
                text
            } else {
                text.strip_prefix("    ")
                    .expect("the hanging indent")
                    .to_owned()
            }
        })
        .collect();
    assert_eq!(rejoined, command);
}
