use crate::style::ColorLevel;

use super::*;

fn caps(color: ColorLevel, width: u16) -> Caps {
    Caps::new(color, true, Some(width), true)
}

fn colour() -> Caps {
    caps(ColorLevel::Ansi16, 80)
}

fn text(spans: &[Span<'_>]) -> String {
    spans.iter().map(|span| &*span.content).collect()
}

/// The style of the span that holds `needle`.
fn style_at(spans: &[Span<'_>], needle: &str) -> Style {
    spans
        .iter()
        .find(|span| span.content.contains(needle))
        .unwrap_or_else(|| panic!("no span holds {needle:?} in {spans:?}"))
        .style
}

fn fg(color: Color) -> Style {
    Style::new().fg(color)
}

#[test]
fn rust_tokens_take_palette_colours() {
    let mut rust = Highlighter::new("rust", colour().theme(ThemeMode::Dark));
    let spans = rust.line("fn main() { let s = \"hi\\n\"; return 42; } // done");

    assert_eq!(
        text(&spans),
        "fn main() { let s = \"hi\\n\"; return 42; } // done"
    );
    assert_eq!(style_at(&spans, "fn"), fg(Color::Magenta));
    assert_eq!(style_at(&spans, "main"), fg(Color::Cyan));
    assert_eq!(style_at(&spans, "let"), fg(Color::Magenta));
    assert_eq!(style_at(&spans, "hi"), fg(Color::Green));
    assert_eq!(style_at(&spans, "\\n"), fg(Color::Cyan));
    assert_eq!(style_at(&spans, "42"), fg(Color::Yellow));
    assert_eq!(style_at(&spans, " s "), Style::new());
    assert_eq!(
        style_at(&spans, "done"),
        Style::new().add_modifier(Modifier::DIM)
    );
}

#[test]
fn comments_follow_the_theme_mode() {
    let mut python = Highlighter::new("python", colour().theme(ThemeMode::Light));
    assert_eq!(
        style_at(&python.line("x = 1  # note"), "note"),
        Style::new().add_modifier(Modifier::ITALIC)
    );
}

#[test]
fn the_grammar_state_carries_to_the_next_line() {
    let mut rust = Highlighter::new("rs", colour().theme(ThemeMode::Dark));
    let dim = Style::new().add_modifier(Modifier::DIM);

    assert_eq!(style_at(&rust.line("/* opened"), "opened"), dim);
    let second = rust.line("still inside */ let x = 1;");
    assert_eq!(style_at(&second, "still inside"), dim);
    assert_eq!(style_at(&second, "let"), fg(Color::Magenta));
}

#[test]
fn a_cloned_highlighter_does_not_advance_the_original() {
    let mut rust = Highlighter::new("rust", colour().theme(ThemeMode::Dark));
    rust.line("/* opened");
    rust.clone().line("closed */");

    let dim = Style::new().add_modifier(Modifier::DIM);
    assert_eq!(style_at(&rust.line("let x"), "let x"), dim);
}

#[test]
fn an_unknown_language_is_plain_text() {
    for language in ["", "nosuchlang", "text", "txt", "kotlin"] {
        let mut plain = Highlighter::new(language, colour().theme(ThemeMode::Dark));
        assert_eq!(
            plain.line("fn main() {}"),
            [Span::raw("fn main() {}")],
            "{language:?}"
        );
    }
}

#[test]
fn without_colour_code_is_plain_text() {
    let mut rust = Highlighter::new("rust", caps(ColorLevel::None, 80).theme(ThemeMode::Dark));
    assert_eq!(
        rust.line("fn main() {} // note"),
        [Span::raw("fn main() {} // note")]
    );
}

#[test]
fn every_alias_names_a_bundled_grammar() {
    for (alias, token) in ALIASES {
        assert!(syntax_for(alias).is_some(), "{alias} -> {token}");
    }
}

#[test]
fn labels_are_matched_whatever_their_case_and_padding() {
    for language in ["Rust", " rust ", "RS"] {
        let mut rust = Highlighter::new(language, colour().theme(ThemeMode::Dark));
        assert_eq!(
            style_at(&rust.line("fn x() {}"), "fn"),
            fg(Color::Magenta),
            "{language:?}"
        );
    }
}

#[test]
fn typescript_is_read_as_javascript() {
    let mut ts = Highlighter::new("typescript", colour().theme(ThemeMode::Dark));
    let spans = ts.line("const answer = 'yes';");
    assert_eq!(style_at(&spans, "const"), fg(Color::Magenta));
    assert_eq!(style_at(&spans, "yes"), fg(Color::Green));
}

#[test]
fn every_language_the_code_tool_runs_has_a_grammar() {
    for language in [
        "python",
        "python3",
        "javascript",
        "js",
        "node",
        "bash",
        "sh",
        "ruby",
        "go",
    ] {
        assert!(syntax_for(language).is_some(), "{language}");
    }
}

#[test]
fn every_palette_entry_names_a_scope() {
    assert_eq!(SCOPES.len(), PALETTE.len());
}

#[test]
fn markup_tells_tags_from_attributes() {
    let mut html = Highlighter::new("html", colour().theme(ThemeMode::Dark));
    let spans = html.line("<div class=\"note\">text</div>");
    assert_eq!(style_at(&spans, "div"), fg(Color::Cyan));
    assert_eq!(style_at(&spans, "class"), fg(Color::Yellow));
    assert_eq!(style_at(&spans, "note"), fg(Color::Green));
    assert_eq!(style_at(&spans, "text"), Style::new());
}

#[test]
fn a_diff_block_marks_added_and_removed_lines() {
    let mut diff = Highlighter::new("diff", colour().theme(ThemeMode::Dark));
    assert_eq!(style_at(&diff.line("-old"), "old"), fg(Color::Red));
    assert_eq!(style_at(&diff.line("+new"), "new"), fg(Color::Green));
    assert_eq!(style_at(&diff.line(" same"), "same"), Style::new());
}

#[test]
fn only_palette_colours_are_used() {
    let samples = [
        (
            "rust",
            "pub struct A<'a> { x: &'a str } impl A<'_> { fn f(&self) -> u8 { 1 } }",
        ),
        (
            "python",
            "class A(B):\n    def f(self, x: int = 3) -> str: return f\"{x}\"",
        ),
        (
            "js",
            "export default async function f(a) { return `${a}` + /re/.test(a); }",
        ),
        (
            "go",
            "func (s *Server) Run(ctx context.Context) error { return nil }",
        ),
        ("json", "{\"a\": [1, true, null, \"s\"]}"),
        ("yaml", "key: value\nlist:\n  - 1\n  - yes"),
        ("html", "<a href=\"x\" class='y'>text</a><!-- c -->"),
        ("sh", "for f in *.rs; do echo \"$f\" | wc -l; done # count"),
        ("sql", "SELECT a, count(*) FROM t WHERE b = 'x' GROUP BY a;"),
        (
            "c",
            "#include <stdio.h>\nint main(void) { printf(\"%d\", 1); return 0; }",
        ),
    ];
    let palette = [Color::Magenta, Color::Green, Color::Yellow, Color::Cyan];
    for (language, code) in samples {
        let lines = highlight(code, language, &colour(), ThemeMode::Dark);
        let colours: Vec<Color> = lines
            .iter()
            .flat_map(|line| &line.spans)
            .filter_map(|span| span.style.fg)
            .collect();
        assert!(!colours.is_empty(), "{language} got no colour at all");
        for colour in colours {
            assert!(palette.contains(&colour), "{language} used {colour:?}");
        }
    }
}

#[test]
fn control_characters_in_code_cannot_reach_the_terminal() {
    let mut rust = Highlighter::new("rust", colour().theme(ThemeMode::Dark));
    let spans = rust.line("\tlet s = \"\u{1b}[2J\u{202e}\";");
    assert_eq!(text(&spans), "    let s = \"\\u{1b}[2J\\u{202e}\";");
}

#[test]
fn tabs_after_text_stop_at_the_same_columns_as_in_the_source() {
    let mut go = Highlighter::new("go", colour().theme(ThemeMode::Dark));
    assert_eq!(text(&go.line("x\t:= 1\t// c")), "x   := 1    // c");
}

/// Text with no blank in it, as encoded data has.
fn base64(len: usize) -> String {
    "QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVphYmNkZWZnaGlqa2xtbm9wcXJzdHV2d3h5ejAxMjM0NTY3ODkrLw"
        .chars()
        .cycle()
        .take(len)
        .collect()
}

#[test]
fn a_very_long_line_is_not_given_to_the_grammar() {
    let mut rust = Highlighter::new("rust", colour().theme(ThemeMode::Dark));
    let long = "let value = other + 1; ".repeat(LONGEST_HIGHLIGHTED_LINE / 23 + 1);
    assert_eq!(rust.line(&long), [Span::raw(long.clone())]);
    assert_eq!(
        style_at(&rust.line("let y = 1;"), "let"),
        fg(Color::Magenta)
    );
}

#[test]
fn no_bundled_grammar_is_run_over_a_line_of_encoded_data() {
    // Each of these took a grammar from a tenth of a second to several
    // seconds in a debug build: JavaScript and C# over the first, CSS and
    // shell over the second.
    let blob = format!("const s = \"{}\";", base64(1500));
    let padded = format!("a {{{}}}", " ".repeat(1500));
    let before = grammar_runs();
    for syntax in SYNTAXES.syntaxes() {
        let mut highlighter = Highlighter::new(&syntax.name, colour().theme(ThemeMode::Dark));
        for line in [&blob, &padded] {
            assert_eq!(
                highlighter.line(line),
                [Span::raw(line.clone())],
                "{}",
                syntax.name
            );
        }
    }
    assert_eq!(grammar_runs(), before);
}

#[test]
fn a_line_passed_by_leaves_the_grammar_where_it_was() {
    let mut rust = Highlighter::new("rust", colour().theme(ThemeMode::Dark));
    let opens_a_comment = format!("/* {}", base64(LONGEST_HIGHLIGHTED_RUN + 1));
    assert_eq!(
        rust.line(&opens_a_comment),
        [Span::raw(opens_a_comment.clone())]
    );
    assert_eq!(
        style_at(&rust.line("let y = 1;"), "let"),
        fg(Color::Magenta)
    );
}

#[test]
fn ordinary_long_tokens_are_still_highlighted() {
    let mut js = Highlighter::new("js", colour().theme(ThemeMode::Dark));
    let digest = base64(LONGEST_HIGHLIGHTED_RUN - 20);
    let spans = js.line(&format!("const integrity = \"sha512-{digest}\";"));
    assert_eq!(style_at(&spans, "const"), fg(Color::Magenta));
    assert_eq!(style_at(&spans, "sha512"), fg(Color::Green));

    let mut python = Highlighter::new("py", colour().theme(ThemeMode::Dark));
    let indented = format!("{}return 1", " ".repeat(LONGEST_HIGHLIGHTED_RUN));
    assert_eq!(
        style_at(&python.line(&indented), "return"),
        fg(Color::Magenta)
    );
}

#[test]
fn highlighted_code_is_wrapped_to_the_stream_width() {
    let code = "fn main() {\n    println!(\"a long line that will not fit\");\n\n}";
    let narrow = caps(ColorLevel::Ansi16, 20);
    let lines = highlight(code, "rust", &narrow, ThemeMode::Dark);

    let rows: Vec<String> = lines.iter().map(|line| text(&line.spans)).collect();
    assert_eq!(
        rows,
        [
            "fn main() {",
            "    println!(\"a long",
            " line that will not ",
            "fit\");",
            "",
            "}",
        ]
    );
    assert_eq!(style_at(&lines[2].spans, "line that"), fg(Color::Green));
}
