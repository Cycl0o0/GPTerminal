use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

use super::*;
use crate::layout;
use crate::style::ColorLevel;

/// A document with every element, nested the ways answers nest them.
pub(super) const EVERYTHING: &str = "\
# Title with `code`

Intro paragraph with **bold**, *italic*, ~~gone~~ and a [link](https://example.com/docs).
Second line of the same paragraph.

## Steps

1. First step
2. Second step with a longer explanation that will need to wrap around
   - nested bullet
   - another one

     with a second paragraph
3. Third

- [x] done
- [ ] todo

> A quote that goes on for a while so that it wraps.
>
> - quoted item
>
> ```sh
> echo quoted
> ```

```rust
fn main() {
\tprintln!(\"hello\"); // greet

}
```

| Name | Type | Notes |
|:-----|-----:|:-----:|
| alpha | 1 | first |
| beta | 22 | 日本語 with a longer note that has to wrap |

---

Done. 日本語のテキストも折り返されます。 👨‍👩‍👧 <br> after the break
";

/// A colour terminal of exactly `width` columns, including widths below the
/// smallest a real terminal is taken to have.
pub(super) fn caps(width: u16) -> Caps {
    Caps {
        color: ColorLevel::Ansi16,
        unicode: true,
        width,
        tty: true,
    }
}

fn text(line: &Line<'_>) -> String {
    line.spans.iter().map(|span| &*span.content).collect()
}

/// The rows of `source` drawn `width` columns wide, as text.
fn rows(source: &str, width: u16) -> Vec<String> {
    render(source, &caps(width), ThemeMode::Dark)
        .iter()
        .map(text)
        .collect()
}

fn draw(source: &str) -> Vec<Line<'static>> {
    render(source, &caps(80), ThemeMode::Dark)
}

/// The style of the span that holds `needle`.
fn style_at(lines: &[Line<'_>], needle: &str) -> Style {
    lines
        .iter()
        .flat_map(|line| &line.spans)
        .find(|span| span.content.contains(needle))
        .unwrap_or_else(|| panic!("no span holds {needle:?} in {lines:?}"))
        .style
}

fn bold() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}

fn dim() -> Style {
    Style::new().add_modifier(Modifier::DIM)
}

#[test]
fn an_empty_document_draws_nothing() {
    assert_eq!(rows("", 80), Vec::<String>::new());
    assert_eq!(rows("\n\n  \n", 80), Vec::<String>::new());
}

#[test]
fn blocks_with_nothing_to_show_take_no_room() {
    let source = "before\n\n#\n\n```rust\n```\n\n[only]: https://a.definition\n\n![]()\n\nafter\n";
    assert_eq!(rows(source, 80), ["before", "", "after"]);
}

#[test]
fn a_paragraph_is_wrapped_and_its_line_breaks_are_spaces() {
    assert_eq!(
        rows("The quick brown fox\njumps over the lazy dog.\n", 24),
        ["The quick brown fox", "jumps over the lazy dog."]
    );
    assert_eq!(
        rows("The quick brown fox\njumps over the lazy dog.\n", 30),
        ["The quick brown fox jumps over", "the lazy dog."]
    );
}

#[test]
fn prose_stops_at_100_columns_on_a_wider_terminal() {
    let source = "word ".repeat(60);
    let lines = rows(&source, 200);
    assert_eq!(lines.len(), 3);
    assert!(lines.iter().all(|line| line.len() == 99), "{lines:?}");
}

#[test]
fn blocks_are_one_blank_line_apart_however_they_were_written() {
    assert_eq!(
        rows("# Title\ntext\n\n\n\nmore\n***\n", 20),
        ["Title", "", "text", "", "more", "", "────────────────────"]
    );
}

#[test]
fn headings_are_bold_and_the_top_level_is_accented() {
    let lines = draw("# One\n\n## Two\n\n#### Four `code`\n");
    assert_eq!(style_at(&lines, "One"), bold().fg(Color::Cyan));
    assert_eq!(style_at(&lines, "Two"), bold());
    assert_eq!(style_at(&lines, "Four"), bold());
    assert_eq!(style_at(&lines, "code"), Style::new().fg(Color::Magenta));
}

#[test]
fn inline_styles_nest() {
    let lines = draw("plain *it **both** it* ~~gone~~ `code` **strong `code`**\n");
    let italic = Style::new().add_modifier(Modifier::ITALIC);
    assert_eq!(
        lines[0].spans,
        [
            Span::raw("plain "),
            Span::styled("it ", italic),
            Span::styled("both", italic.add_modifier(Modifier::BOLD)),
            Span::styled(" it", italic),
            Span::raw(" "),
            Span::styled("gone", Style::new().add_modifier(Modifier::CROSSED_OUT)),
            Span::raw(" "),
            Span::styled("code", Style::new().fg(Color::Magenta)),
            Span::raw(" "),
            Span::styled("strong ", bold()),
            Span::styled("code", Style::new().fg(Color::Magenta)),
        ]
    );
}

#[test]
fn a_code_span_is_neither_bold_nor_slanted_whatever_it_stands_in() {
    let code = Style::new().fg(Color::Magenta);
    assert_eq!(style_at(&draw("# Use `cargo` now\n"), "cargo"), code);
    assert_eq!(style_at(&draw("*see `x` here*\n"), "x"), code);
    assert_eq!(style_at(&draw("***both `y` at once***\n"), "y"), code);
    // What says it is a link, or struck out, stays.
    assert_eq!(
        style_at(&draw("[`z`](https://example.com)\n"), "z"),
        code.add_modifier(Modifier::UNDERLINED)
    );
    assert_eq!(
        style_at(&draw("~~`old`~~\n"), "old"),
        code.add_modifier(Modifier::CROSSED_OUT)
    );
}

#[test]
fn without_colour_a_code_span_keeps_its_backticks() {
    let plain = Caps::new(ColorLevel::None, true, Some(60), false);
    let lines = render(
        "Run `rm -rf build` then **`make`**.\n",
        &plain,
        ThemeMode::Dark,
    );
    assert_eq!(
        lines[0].spans,
        [
            Span::raw("Run "),
            Span::styled("`", dim()),
            Span::raw("rm -rf build"),
            Span::styled("`", dim()),
            Span::raw(" then "),
            Span::styled("`", dim()),
            Span::raw("make"),
            Span::styled("`", dim()),
            Span::raw("."),
        ]
    );
    // With colour the colour says it, and the backticks would be noise.
    assert_eq!(rows("Run `make`.\n", 60), ["Run make."]);
}

#[test]
fn a_link_is_underlined_and_followed_by_its_address() {
    let underlined = Style::new().add_modifier(Modifier::UNDERLINED);
    let lines = draw("See [the docs](https://example.com/docs) now.\n");
    assert_eq!(
        lines[0].spans,
        [
            Span::raw("See "),
            Span::styled("the docs", underlined),
            Span::styled(" (https://example.com/docs)", dim()),
            Span::raw(" now."),
        ]
    );
}

#[test]
fn an_address_is_not_repeated_when_it_is_the_link_text() {
    assert_eq!(
        rows(
            "<https://example.com> and [https://b.example](https://b.example)\n",
            80
        ),
        ["https://example.com and https://b.example"]
    );
    assert_eq!(
        rows("Mail <me@example.com>.\n", 80),
        ["Mail me@example.com."]
    );
}

#[test]
fn reference_links_and_images_show_where_they_lead() {
    assert_eq!(
        rows(
            "[ref]: https://r.example\n\n[text][ref] and ![diagram](img/a.png) and ![](b.png)\n",
            80
        ),
        ["text (https://r.example) and diagram (img/a.png) and b.png"]
    );
    assert_eq!(
        rows(
            "[Ref]: https://r.example\n[img]: i.png\n\n[ref], [a][REF], [b][] and ![alt][img]\n\n[b]: https://b.example\n",
            80
        ),
        [
            "ref (https://r.example), a (https://r.example), [b][] and alt (i.png)",
            "",
            "[b]: https://b.example",
        ]
    );
}

#[test]
fn a_definition_written_after_its_use_is_drawn_where_it_stands() {
    let source = "See [the *docs*][1], ![a chart][c] and [spec].\n\nMore.\n\n[1]: https://example.com/docs\n[c]: chart.png \"Title\"\n[Spec]:\n  https://example.com/spec\n[unused]: https://example.com/unused\n\nThen [again][1] and [spec].\n";
    let lines = draw(source);
    assert_eq!(
        lines.iter().map(text).collect::<Vec<_>>(),
        [
            "See [the docs][1], ![a chart][c] and [spec].",
            "",
            "More.",
            "",
            "[1]: https://example.com/docs",
            "[c]: chart.png",
            "[Spec]: https://example.com/spec",
            "",
            "Then again (https://example.com/docs) and spec (https://example.com/spec).",
        ]
    );
    // The link text keeps its own styles, and nothing marks it as a link.
    assert_eq!(
        style_at(&lines, "docs"),
        Style::new().add_modifier(Modifier::ITALIC)
    );
    assert_eq!(style_at(&lines, "[1]: "), dim());
}

#[test]
fn a_definition_inside_a_quote_or_an_item_is_drawn_there() {
    assert_eq!(
        rows(
            "> See [a] here.\n>\n> [a]: https://a.example\n\n- Read [b].\n\n  [b]: https://b.example\n- next\n",
            80
        ),
        [
            "│ See [a] here.",
            "│",
            "│ [a]: https://a.example",
            "",
            "• Read [b].",
            "",
            "  [b]: https://b.example",
            "• next",
        ]
    );
}

#[test]
fn text_right_under_a_definition_is_the_rest_of_its_paragraph() {
    // Without the definition above it, each of these would be something
    // else: indented code, a list that starts at ten, an empty item.
    assert_eq!(
        rows(
            "[docs]: https://example.com\n    see the docs\n\nnext\n",
            30
        ),
        ["see the docs", "", "next"]
    );
    assert_eq!(
        rows("[docs]: https://example.com\n10. ten\n", 30),
        ["10. ten"]
    );
    assert_eq!(
        style_at(
            &render(
                "[docs]: https://example.com\n10. ten\n",
                &caps(30),
                ThemeMode::Dark
            ),
            "10."
        ),
        Style::new()
    );
    assert_eq!(
        rows("[docs]: https://example.com\n-\nx\n\nnext\n", 30),
        ["- x", "", "next"]
    );
}

#[test]
fn an_undefined_reference_stays_as_written() {
    assert_eq!(
        rows("See [1] and [text][nowhere].\n", 80),
        ["See [1] and [text][nowhere]."]
    );
}

#[test]
fn bullets_and_numbers_hang_their_wrapped_text() {
    assert_eq!(
        rows("- first item that wraps\n- second\n", 14),
        ["• first item", "  that wraps", "• second"]
    );
    assert_eq!(
        rows("9. ninth item wraps\n10. tenth item wraps\n", 14),
        ["9. ninth item", "   wraps", "10. tenth item", "    wraps"]
    );
    assert_eq!(style_at(&draw("- item\n"), "•"), dim());
    assert_eq!(style_at(&draw("3. item\n"), "3."), dim());
}

#[test]
fn a_numbered_list_counts_on_from_its_first_number() {
    assert_eq!(rows("7. a\n1. b\n1. c\n", 20), ["7. a", "8. b", "9. c"]);
}

#[test]
fn nested_lists_indent_under_their_item() {
    let source = "- fruit\n  - apple\n    1. peeled\n    2. sliced\n  - pear\n- bread\n";
    assert_eq!(
        rows(source, 40),
        [
            "• fruit",
            "  • apple",
            "    1. peeled",
            "    2. sliced",
            "  • pear",
            "• bread",
        ]
    );
}

#[test]
fn a_list_is_as_loose_as_it_was_written() {
    assert_eq!(rows("- a\n- b\n- c\n", 20), ["• a", "• b", "• c"]);
    assert_eq!(
        rows("- a\n\n- b\n\n- c\n", 20),
        ["• a", "", "• b", "", "• c"]
    );
    assert_eq!(rows("- a\n- b\n\n- c\n", 20), ["• a", "• b", "", "• c"]);
}

#[test]
fn an_item_holds_paragraphs_code_and_quotes() {
    let source = "1. intro\n\n   more\n\n   ```\n   code\n   ```\n   > said\n2. next\n";
    assert_eq!(
        rows(source, 30),
        [
            "1. intro",
            "",
            "   more",
            "",
            "   │ code",
            "   │ said",
            "2. next",
        ]
    );
}

#[test]
fn task_items_show_their_state() {
    assert_eq!(
        rows("- [x] done\n- [ ] todo\n", 20),
        ["• [x] done", "• [ ] todo"]
    );
}

#[test]
fn an_empty_item_keeps_its_marker() {
    assert_eq!(rows("- a\n-\n- c\n", 20), ["• a", "•", "• c"]);
}

#[test]
fn a_quote_has_a_dim_rule_down_its_side() {
    let source = "> first line that wraps\n>\n> second\n> > inner\n";
    let lines = render(source, &caps(16), ThemeMode::Dark);
    assert_eq!(
        lines.iter().map(text).collect::<Vec<_>>(),
        [
            "│ first line",
            "│ that wraps",
            "│",
            "│ second",
            "│",
            "│ │ inner"
        ]
    );
    assert_eq!(lines[0].spans[0], Span::styled("│ ", dim()));
    assert_eq!(lines[0].spans[1], Span::raw("first line"));
    assert_eq!(lines[2].spans, [Span::styled("│", dim())]);
}

#[test]
fn code_is_highlighted_behind_a_dim_rule() {
    let lines = draw("```rust\nlet x = \"s\"; // c\n```\n");
    assert_eq!(text(&lines[0]), "│ let x = \"s\"; // c");
    assert_eq!(lines[0].spans[0], Span::styled("│ ", dim()));
    assert_eq!(style_at(&lines, "let"), Style::new().fg(Color::Magenta));
    assert_eq!(style_at(&lines, "\"s\""), Style::new().fg(Color::Green));
    assert_eq!(style_at(&lines, "// c"), dim());
}

#[test]
fn code_keeps_its_blank_lines_and_indentation() {
    let source = "```\n\nfn a() {\n\tb();\n\n}\n\n```\n";
    assert_eq!(
        rows(source, 40),
        ["│", "│ fn a() {", "│     b();", "│", "│ }", "│"]
    );
}

#[test]
fn a_long_line_of_code_continues_behind_the_rule() {
    assert_eq!(
        rows("```\nlet total = price * quantity;\n```\n", 16),
        ["│ let total = pr", "│ ice * quantity", "│ ;"]
    );
}

#[test]
fn code_uses_the_whole_width_where_prose_would_stop() {
    let source = format!("```\n{}\n```\n", "x".repeat(150));
    assert_eq!(rows(&source, 200), [format!("│ {}", "x".repeat(150))]);
}

#[test]
fn the_language_is_the_first_word_of_the_fence() {
    for fence in [
        "```rust",
        "```rust,ignore",
        "``` rust title=\"x\"",
        "~~~rust",
    ] {
        let lines = draw(&format!("{fence}\nfn x() {{}}\n```\n~~~\n"));
        assert_eq!(
            style_at(&lines, "fn"),
            Style::new().fg(Color::Magenta),
            "{fence}"
        );
    }
}

#[test]
fn code_without_a_known_language_is_plain() {
    for source in [
        "```\nfn x() {}\n```\n",
        "```nosuch\nfn x() {}\n```\n",
        "    fn x() {}\n",
    ] {
        let lines = draw(source);
        assert_eq!(
            lines[0].spans,
            [Span::styled("│ ", dim()), Span::raw("fn x() {}")],
            "{source:?}"
        );
    }
}

#[test]
fn an_unclosed_fence_runs_to_the_end() {
    assert_eq!(rows("```\none\ntwo", 20), ["│ one", "│ two"]);
}

#[test]
fn a_table_is_aligned_in_columns_without_borders() {
    let source = "\
| Name | Count | State |
|:-----|------:|:-----:|
| alpha | 1 | ok |
| b | 1200 | pending |
";
    let lines = render(source, &caps(60), ThemeMode::Dark);
    assert_eq!(
        lines.iter().map(text).collect::<Vec<_>>(),
        [
            "Name   Count   State",
            "alpha      1    ok",
            "b       1200  pending",
        ]
    );
    assert_eq!(style_at(&lines, "Name"), bold());
    assert_eq!(style_at(&lines, "alpha"), Style::new());
}

#[test]
fn table_columns_are_measured_in_terminal_columns() {
    let source = "| 名前 | n |\n|---|---|\n| 日本語 | 1 |\n| é | 22 |\n| 👨‍👩‍👧 | 3 |\n";
    assert_eq!(
        rows(source, 40),
        ["名前    n", "日本語  1", "é       22", "👨‍👩‍👧      3"]
    );
}

#[test]
fn cells_keep_their_inline_styles() {
    let lines = draw("| a | b |\n|---|---|\n| `x` | **y** [z](u) |\n");
    assert_eq!(style_at(&lines[1..], "x"), Style::new().fg(Color::Magenta));
    assert_eq!(style_at(&lines[1..], "y"), bold());
    assert_eq!(text(&lines[1]), "x  y z (u)");
}

#[test]
fn a_wide_table_wraps_its_widest_columns() {
    let source = "\
| Key | Meaning |
|-----|---------|
| timeout | How long a command may run before it is stopped |
| retries | Attempts |
";
    assert_eq!(
        rows(source, 34),
        [
            "Key      Meaning",
            "",
            "timeout  How long a command may",
            "         run before it is stopped",
            "",
            "retries  Attempts",
        ]
    );
}

#[test]
fn a_table_too_wide_for_columns_becomes_records() {
    let source = "\
| Name | Type | Default | Meaning |
|------|------|---------|---------|
| command_timeout | seconds | 120 | How long a command may run |
| approval_mode | enum | default | When to ask before acting |
";
    let lines = render(source, &caps(28), ThemeMode::Dark);
    assert_eq!(
        lines.iter().map(text).collect::<Vec<_>>(),
        [
            "Name: command_timeout",
            "Type: seconds",
            "Default: 120",
            "Meaning: How long a",
            "  command may run",
            "",
            "Name: approval_mode",
            "Type: enum",
            "Default: default",
            "Meaning: When to ask",
            "  before acting",
        ]
    );
    assert_eq!(style_at(&lines, "Name"), bold());
}

#[test]
fn a_line_break_tag_breaks_the_line_and_other_html_is_shown() {
    assert_eq!(
        rows("one<br>two<br/>three <kbd>x</kbd>\n", 40),
        ["one", "two", "three <kbd>x</kbd>"]
    );
    assert_eq!(
        rows("| a |\n|---|\n| 1<br>2 |\n| 3 |\n", 40),
        ["a", "", "1", "2", "", "3"]
    );
    assert_eq!(
        rows("<details>\n<summary>More</summary>\n</details>\n", 40),
        ["<details>", "<summary>More</summary>", "</details>"]
    );
}

#[test]
fn a_hard_break_starts_a_new_row() {
    assert_eq!(rows("one  \ntwo\\\nthree\n", 40), ["one", "two", "three"]);
}

#[test]
fn text_in_any_script_wraps_by_what_it_occupies() {
    assert_eq!(
        rows("日本語のテキストも折り返されます。\n", 12),
        ["日本語のテキ", "ストも折り返", "されます。"]
    );
    assert_eq!(
        rows("emoji 👨‍👩‍👧 family 🇫🇷 flag\n", 9),
        ["emoji 👨‍👩‍👧", "family 🇫🇷", "flag"]
    );
}

#[test]
fn the_ascii_glyph_set_draws_with_ascii() {
    let ascii = Caps::new(ColorLevel::None, false, Some(20), false);
    let source = "- item\n\n> quote\n\n```\ncode\n```\n\n---\n";
    let lines: Vec<String> = render(source, &ascii, ThemeMode::Dark)
        .iter()
        .map(text)
        .collect();
    assert_eq!(
        lines,
        [
            "* item",
            "",
            "| quote",
            "",
            "| code",
            "",
            "--------------------",
        ]
    );
}

#[test]
fn without_colour_only_modifiers_are_left() {
    let plain = Caps::new(ColorLevel::None, true, Some(60), false);
    let lines = render(EVERYTHING, &plain, ThemeMode::Dark);
    for span in lines.iter().flat_map(|line| &line.spans) {
        assert_eq!((span.style.fg, span.style.bg), (None, None), "{span:?}");
    }
    assert_eq!(style_at(&lines, "Title"), bold());
    assert_eq!(style_at(&lines, "println"), Style::new());
}

#[test]
fn a_light_theme_marks_secondary_text_with_italics() {
    let lines = render("> quote\n", &caps(40), ThemeMode::Light);
    assert_eq!(
        lines[0].spans[0],
        Span::styled("│ ", Style::new().add_modifier(Modifier::ITALIC))
    );
}

#[test]
fn nothing_is_wider_than_the_stream_or_padded_on_the_right() {
    for width in 8..=110 {
        for unicode in [true, false] {
            let caps = Caps {
                unicode,
                ..caps(width)
            };
            for line in render(EVERYTHING, &caps, ThemeMode::Dark) {
                let row = text(&line);
                assert!(
                    layout::width(&row) <= usize::from(width),
                    "{row:?} is wider than {width}"
                );
                assert_eq!(row.trim_end(), row, "width {width}");
            }
        }
    }
}

#[test]
fn every_word_survives_at_any_width() {
    let words = |rows: &[String]| -> String {
        rows.concat()
            .chars()
            .filter(|c| c.is_alphabetic())
            .collect()
    };
    // Letters only: where an item has no room for its marker, the number in
    // it goes too. A table that does not fit repeats its headings, so it is
    // left out.
    let source: String = EVERYTHING
        .lines()
        .filter(|line| !line.starts_with('|'))
        .map(|line| format!("{line}\n"))
        .collect();
    let wide = words(&rows(&source, 100));
    assert!(wide.contains("StepsFirststepSecondstep"), "{wide}");
    for width in [1, 2, 9, 20, 27, 40, 63, 80] {
        assert_eq!(words(&rows(&source, width)), wide, "width {width}");
    }
}

#[test]
fn a_document_does_not_start_or_end_with_a_blank_line() {
    for width in [20, 50, 100] {
        let lines = rows(EVERYTHING, width);
        assert_ne!(lines.first().map(String::as_str), Some(""));
        assert_ne!(lines.last().map(String::as_str), Some(""));
        assert!(
            !lines
                .windows(2)
                .any(|pair| pair[0].is_empty() && pair[1].is_empty())
        );
    }
}

#[test]
fn control_characters_cannot_reach_the_terminal() {
    let source = "text \u{1b}[31m `code\u{1b}[0m` [l\u{7}](<http://x\u{1b}/>)\n\n```\n\u{1b}]0;title\u{7}\n```\n\n| \u{1b}[1m |\n|---|\n| \u{9b}2J |\n";
    let lines = rows(source, 80);
    assert!(
        lines
            .iter()
            .all(|line| !line.contains(|c: char| c.is_control())),
        "{lines:?}"
    );
    assert_eq!(
        lines[0],
        "text \\u{1b}[31m code\\u{1b}[0m l\\u{7} (http://x\\u{1b}/)"
    );
    assert_eq!(lines[2], "│ \\u{1b}]0;title\\u{7}");
}

#[test]
fn nesting_stops_where_the_text_would_run_out_of_room() {
    // Eleven rules leave eight columns of thirty; a twelfth would not.
    let quotes = format!("{}deep words here\n", "> ".repeat(5000));
    let rule = "│ ".repeat(11);
    assert_eq!(
        rows(&quotes, 30),
        [
            format!("{rule}deep"),
            format!("{rule}words"),
            format!("{rule}here")
        ]
    );

    let items = format!("{}inner\n", "- ".repeat(2000));
    assert_eq!(rows(&items, 30), [format!("{}inner", "• ".repeat(11))]);
}

#[test]
fn deep_nesting_never_reaches_past_a_narrow_stream() {
    let bullets: String = (0..12)
        .map(|depth| format!("{}- level {depth} words here\n", "  ".repeat(depth)))
        .collect();
    let numbers = format!("{}some numbered words here\n", "1. ".repeat(8));
    let quotes = format!("{}some quoted words here\n", "> ".repeat(16));
    let mixed = "> - > 1. > - > quoted, listed and quoted again\n> - > 1. > - > ```\n> - > 1. > - > let code = \"in the middle of it all\";\n";
    for source in [bullets.as_str(), &numbers, &quotes, mixed] {
        for width in [20, 24, 35, 36, 40] {
            let drawn = rows(source, width);
            for row in &drawn {
                assert!(
                    layout::width(row) <= usize::from(width),
                    "{row:?} is wider than {width}"
                );
            }
            let letters =
                |text: &str| -> String { text.chars().filter(|c| c.is_alphabetic()).collect() };
            assert_eq!(letters(&drawn.concat()), letters(source), "width {width}");
        }
    }
    // What does fit is still drawn as a list: six levels of twenty columns.
    assert_eq!(
        rows(&bullets, 20)[..7],
        [
            "• level 0 words here",
            "  • level 1 words",
            "    here",
            "    • level 2 words",
            "      here",
            "      • level 3",
            "        words here",
        ]
    );
}

#[test]
fn a_task_keeps_its_state_where_its_item_has_no_room_for_a_marker() {
    assert_eq!(
        rows("- [x] done\n- [ ] todo\n", 8),
        ["[x] done", "[ ] todo"]
    );
}

#[test]
fn any_line_ending_ends_a_line() {
    let source = "para\n\n- a\n- b\n\n  more\n\n```\ncode\n\nmore\n```\n\n> quote\n>\n> end\n";
    let whole = rows(source, 40);
    assert_eq!(whole[2..4], ["• a", "• b"]);
    assert_eq!(rows(&source.replace('\n', "\r"), 40), whole);
    assert_eq!(rows(&source.replace('\n', "\r\n"), 40), whole);
}

#[test]
fn the_narrowest_stream_still_draws_everything() {
    let lines = render(EVERYTHING, &caps(1), ThemeMode::Dark);
    let letters: String = lines
        .iter()
        .map(text)
        .collect::<String>()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect();
    assert!(letters.contains("Introparagraph"));
    assert!(letters.ends_with("afterthebreak"));
}
