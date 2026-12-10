use ratatui::style::Color;

use crate::style::ColorLevel;

use super::*;

/// The change gpterminal-core writes, read back.
fn between(path: &str, before: Option<&str>, after: Option<&str>) -> FileDiff {
    let text = gpterminal_core::diff::unified(std::path::Path::new(path), before, after);
    parse(&text).pop().expect("a change")
}

fn caps(color: ColorLevel, unicode: bool, width: u16) -> Caps {
    Caps::new(color, unicode, Some(width), true)
}

fn colour() -> Caps {
    caps(ColorLevel::Ansi16, true, 80)
}

fn draw(files: &[FileDiff], caps: &Caps, gutter: Gutter) -> Vec<String> {
    render(files, caps, ThemeMode::Dark, gutter)
        .iter()
        .map(text)
        .collect()
}

fn text(line: &Line<'_>) -> String {
    line.spans.iter().map(|span| &*span.content).collect()
}

/// The style of the span that holds `needle` on the first row that has it.
fn style_at(rows: &[Line<'_>], needle: &str) -> Style {
    rows.iter()
        .flat_map(|row| &row.spans)
        .find(|span| span.content.contains(needle))
        .unwrap_or_else(|| panic!("no span holds {needle:?}"))
        .style
}

fn numbered(range: std::ops::RangeInclusive<usize>) -> String {
    range.map(|n| format!("line {n}\n")).collect()
}

const GIT_OUTPUT: &str = "\
diff --git a/src/main.rs b/src/main.rs
index 83db48f..bf2a1c2 100644
--- a/src/main.rs
+++ b/src/main.rs
@@ -10,4 +10,5 @@ fn main() {
     let a = 1;
-    let b = 2;
+    let b = 3;
+    let c = 4;
     run(a, b);
 }
\\ No newline at end of file
diff --git a/docs/new file.md b/docs/new file.md
new file mode 100644
index 0000000..e69de29
diff --git a/old.txt b/old.txt
deleted file mode 100644
index 5626abf..0000000
--- a/old.txt
+++ /dev/null
@@ -1 +0,0 @@
-one
diff --git a/a.rs b/lib/b.rs
similarity index 90%
rename from a.rs
rename to lib/b.rs
diff --git a/logo.png b/logo.png
index 1111111..2222222 100644
Binary files a/logo.png and b/logo.png differ
";

#[test]
fn git_output_is_read_file_by_file() {
    let files = parse(GIT_OUTPUT);
    let summary: Vec<_> = files
        .iter()
        .map(|file| {
            (
                file.old_path.as_deref(),
                file.new_path.as_deref(),
                file.hunks.len(),
                file.binary,
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            (Some("src/main.rs"), Some("src/main.rs"), 1, false),
            (None, Some("docs/new file.md"), 0, false),
            (Some("old.txt"), None, 1, false),
            (Some("a.rs"), Some("lib/b.rs"), 0, false),
            (Some("logo.png"), Some("logo.png"), 0, true),
        ]
    );

    let hunk = &files[0].hunks[0];
    assert_eq!(
        (hunk.old_start, hunk.old_len, hunk.new_start, hunk.new_len),
        (10, 4, 10, 5)
    );
    assert_eq!(hunk.heading, "fn main() {");
    assert_eq!(files[0].stat(), (2, 1));
    let last = hunk.lines.last().expect("the hunk has lines");
    assert_eq!(
        (last.kind, last.text.as_str(), last.no_newline),
        (LineKind::Context, "}", true)
    );
    assert!(!files[1].is_empty());
}

#[test]
fn a_removed_line_that_looks_like_a_header_stays_in_its_hunk() {
    let text = "--- a/x\n+++ b/x\n@@ -1,2 +1,2 @@\n--- old rule\n+++ new rule\n same\n";
    let files = parse(text);
    assert_eq!(files.len(), 1);
    let lines: Vec<_> = files[0].hunks[0]
        .lines
        .iter()
        .map(|line| (line.kind, line.text.as_str()))
        .collect();
    assert_eq!(
        lines,
        [
            (LineKind::Removed, "-- old rule"),
            (LineKind::Added, "++ new rule"),
            (LineKind::Context, "same"),
        ]
    );
}

#[test]
fn text_that_is_not_a_diff_reads_as_nothing() {
    assert_eq!(parse(""), []);
    assert_eq!(parse("No changes.\n"), []);
    assert_eq!(parse("--- a rule\n\nSome prose.\n@@ not a hunk @@\n"), []);
}

#[test]
fn prose_around_a_diff_is_skipped() {
    let text = "Here is the patch:\n\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n\nThat is all.\n";
    let files = parse(text);
    assert_eq!(files.len(), 1);
    assert_eq!(
        files,
        parse("diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n")
    );
}

#[test]
fn a_diff_with_windows_line_endings_is_read() {
    let files = parse("--- a/x\r\n+++ b/x\r\n@@ -1 +1 @@\r\n-a\r\n+b\r\n");
    assert_eq!(files[0].path(), "x");
    assert_eq!(files[0].hunks[0].lines[1].text, "b\r");
}

#[test]
fn a_hunk_cut_short_keeps_what_it_has() {
    let files = parse("--- a/x\n+++ b/x\n@@ -1,9 +1,9 @@\n a\n-b\n+B\n");
    let hunk = &files[0].hunks[0];
    assert_eq!(hunk.lines.len(), 3);
    assert_eq!((hunk.old_len, hunk.new_len), (2, 2));
}

#[test]
fn a_hunk_longer_than_its_header_says_keeps_every_line() {
    let files = parse(
        "--- a/x\n+++ b/x\n@@ -1 +1 @@ fn main\n-a\n+b\n unchanged\n-c\n+d\n+e\n\\ No newline at end of file\n\nprose\n",
    );
    let hunk = &files[0].hunks[0];
    let texts: Vec<_> = hunk.lines.iter().map(|line| line.text.as_str()).collect();
    assert_eq!(texts, ["a", "b", "unchanged", "c", "d", "e"]);
    assert!(hunk.lines[5].no_newline);
    assert_eq!((hunk.old_len, hunk.new_len), (3, 4));
    assert_eq!(
        draw(&files, &caps(ColorLevel::None, false, 40), Gutter::Signs)[..2],
        ["x  +3 -2", "@@ -1,3 +1,4 @@ fn main"]
    );
}

#[test]
fn what_follows_a_complete_hunk_is_not_taken_into_it() {
    // The next file of `diff -u` output, which has no line between files.
    let files =
        parse("--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n--- a/y\n+++ b/y\n@@ -1 +1 @@\n-c\n+d\n");
    assert_eq!(files.len(), 2);
    assert_eq!((files[0].stat(), files[1].stat()), ((1, 1), (1, 1)));

    // The signature under a mailed patch.
    for ending in ["\n", "\r\n"] {
        let patch = "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n-- \n2.53.0\n";
        let mailed = parse(&patch.replace('\n', ending));
        assert_eq!(mailed[0].stat(), (1, 1), "{ending:?}");
    }

    // The commit that follows in `git log -p`, after a blank line.
    let logged = parse("--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n\ncommit 1234\n\n    Subject\n");
    assert_eq!(logged[0].hunks[0].lines.len(), 2);
}

#[test]
fn the_combined_diff_of_a_merge_is_read_as_the_change_to_the_result() {
    let text = "\
diff --cc src/x.rs
index 1111111,2222222..0000000
--- a/src/x.rs
+++ b/src/x.rs
@@@ -1,4 -1,4 +1,8 @@@ fn main
  shared
++<<<<<<< HEAD
 +ours
++=======
+ theirs
++>>>>>>> topic
- only in ours before
 -only in theirs before
--in both before
  end
";
    let files = parse(text);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path(), "src/x.rs");
    let lines: Vec<_> = files[0].hunks[0]
        .lines
        .iter()
        .map(|line| format!("{}{}", line.kind.sign(), line.text))
        .collect();
    assert_eq!(
        lines,
        [
            " shared",
            "+<<<<<<< HEAD",
            "+ours",
            "+=======",
            "+theirs",
            "+>>>>>>> topic",
            "-only in ours before",
            "-only in theirs before",
            "-in both before",
            " end",
        ]
    );
    assert_eq!(
        draw(&files, &colour(), Gutter::Signs)[..2],
        ["src/x.rs  +5 \u{2212}3", "@@ -1,5 +1,7 @@ fn main"]
    );
    // Three parents, three columns.
    let octopus = parse("--- a/x\n+++ b/x\n@@@@ -1 -1 -1 +1,2 @@@@\n   same\n+++new\n");
    assert_eq!(octopus[0].stat(), (1, 0));
}

#[test]
fn a_change_of_mode_alone_is_not_an_empty_diff() {
    let text = "diff --git a/run.sh b/run.sh\nold mode 100644\nnew mode 100755\n";
    let files = parse(text);
    assert_eq!(
        files[0].mode,
        Some(ModeChange {
            old: 0o100644,
            new: 0o100755
        })
    );
    assert!(!files[0].is_empty());
    assert_eq!(
        draw(&files, &colour(), Gutter::Signs),
        ["run.sh  mode 100644 to 100755"]
    );
    // Half of the pair says nothing.
    assert_eq!(parse("diff --git a/x b/x\nnew mode 100755\n")[0].mode, None);
}

#[test]
fn a_hunk_with_line_numbers_no_file_has_is_drawn_without_overflow() {
    let mut diff = between("x", Some("a\nb\n"), Some("a\nc\nd\n"));
    diff.hunks[0].old_start = usize::MAX;
    diff.hunks[0].new_start = usize::MAX;
    let rows = draw(std::slice::from_ref(&diff), &colour(), Gutter::LineNumbers);
    let last = usize::MAX.to_string();
    assert_eq!(rows[2], format!("{last}  a"));
    assert_eq!(rows[5], format!("{last} +d"));

    // Where such numbers would leave the text no room, they are left out.
    let narrow = draw(
        &[diff],
        &caps(ColorLevel::Ansi16, true, 24),
        Gutter::LineNumbers,
    );
    assert_eq!(narrow[narrow.len() - 4..], [" a", "-b", "+c", "+d"]);
    // The longest number a diff that was read can have still fits.
    let read = parse(&format!(
        "--- a/x\n+++ b/x\n@@ -{LAST_LINE} +{LAST_LINE} @@\n-a\n+b\n"
    ));
    let read = draw(
        &read,
        &caps(ColorLevel::Ansi16, true, 20),
        Gutter::LineNumbers,
    );
    assert_eq!(
        read[read.len() - 2..],
        [format!("{LAST_LINE} -a"), format!("{LAST_LINE} +b")]
    );
}

#[test]
fn an_empty_context_line_may_have_lost_its_space() {
    let files = parse("--- a/x\n+++ b/x\n@@ -1,3 +1,3 @@\n a\n\n-b\n+B\n");
    let kinds: Vec<_> = files[0].hunks[0]
        .lines
        .iter()
        .map(|line| line.kind)
        .collect();
    assert_eq!(
        kinds,
        [
            LineKind::Context,
            LineKind::Context,
            LineKind::Removed,
            LineKind::Added
        ]
    );
}

#[test]
fn a_hunk_header_with_impossible_line_numbers_is_not_believed() {
    let huge = usize::MAX;
    let text = format!("--- a/x\n+++ b/x\n@@ -{huge},2 +{huge},2 @@\n-a\n+b\n c\n");
    let files = parse(&text);
    assert_eq!(files[0].hunks, []);

    let far = format!("--- a/x\n+++ b/x\n@@ -{LAST_LINE},2 +{LAST_LINE},2 @@\n-a\n+b\n c\n");
    let rows = draw(&parse(&far), &colour(), Gutter::LineNumbers);
    assert_eq!(
        rows[2..],
        ["1073741824 -a", "1073741824 +b", "1073741825  c"]
    );
}

#[test]
fn a_timestamp_after_the_name_is_not_part_of_it() {
    let files = parse(
        "--- old/x.c\t2024-01-01 10:00:00\n+++ new/x.c\t2024-01-02 10:00:00\n@@ -1 +1 @@\n-a\n+b\n",
    );
    assert_eq!(files[0].old_path.as_deref(), Some("old/x.c"));
    assert_eq!(files[0].new_path.as_deref(), Some("new/x.c"));
}

#[test]
fn a_drawn_diff_has_a_title_dim_hunk_headers_and_signed_lines() {
    let diff = between("src/x.rs", Some("a\nb\nc\n"), Some("a\nB\nc\nd\n"));
    let rows = render(&[diff], &colour(), ThemeMode::Dark, Gutter::Signs);

    let texts: Vec<String> = rows.iter().map(text).collect();
    assert_eq!(
        texts,
        [
            "src/x.rs  +2 \u{2212}1",
            "@@ -1,3 +1,4 @@",
            " a",
            "-b",
            "+B",
            " c",
            "+d"
        ]
    );
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let dim = Style::new().add_modifier(Modifier::DIM);
    assert_eq!(style_at(&rows, "src/x.rs"), bold);
    assert_eq!(style_at(&rows, "+2"), Style::new().fg(Color::Green));
    assert_eq!(style_at(&rows, "\u{2212}1"), Style::new().fg(Color::Red));
    assert_eq!(style_at(&rows, "@@"), dim);
    assert_eq!(
        rows[3].spans[0],
        Span::styled("-", Style::new().fg(Color::Red))
    );
    assert_eq!(style_at(&rows[4..], "B"), Style::new().fg(Color::Green));
    assert_eq!(style_at(&rows[5..], "c"), Style::new());
}

#[test]
fn without_colour_the_signs_still_tell_added_from_removed() {
    let diff = between("x", Some("a\nb\n"), Some("a\nc\n"));
    let plain = caps(ColorLevel::None, false, 80);
    let rows = render(&[diff], &plain, ThemeMode::Dark, Gutter::Signs);

    assert_eq!(
        rows.iter().map(text).collect::<Vec<_>>(),
        ["x  +1 -1", "@@ -1,2 +1,2 @@", " a", "-b", "+c"]
    );
    for span in rows.iter().flat_map(|row| &row.spans) {
        assert_eq!(span.style.fg, None, "{span:?}");
        assert_eq!(span.style.bg, None, "{span:?}");
    }
}

#[test]
fn the_words_that_differ_between_similar_lines_are_bold() {
    let diff = between(
        "x",
        Some("    let total = price * 2;\n"),
        Some("    let total = price * 3 + tax;\n"),
    );
    let rows = render(&[diff], &colour(), ThemeMode::Dark, Gutter::Signs);
    let red = Style::new().fg(Color::Red);
    let green = Style::new().fg(Color::Green);
    let bold = Modifier::BOLD;

    assert_eq!(
        rows[2].spans,
        [
            Span::styled("-", red),
            Span::styled("    let total = price * ", red),
            Span::styled("2", red.add_modifier(bold)),
            Span::styled(";", red),
        ]
    );
    assert_eq!(
        rows[3].spans,
        [
            Span::styled("+", green),
            Span::styled("    let total = price * ", green),
            Span::styled("3 + tax", green.add_modifier(bold)),
            Span::styled(";", green),
        ]
    );
}

#[test]
fn unrelated_lines_get_no_emphasis() {
    let diff = between(
        "x",
        Some("import os\n"),
        Some("fn main() { println!(); }\n"),
    );
    let rows = render(&[diff], &colour(), ThemeMode::Dark, Gutter::Signs);
    for span in rows[2..].iter().flat_map(|row| &row.spans) {
        assert!(
            !span.style.add_modifier.contains(Modifier::BOLD),
            "{span:?}"
        );
    }
}

#[test]
fn replaced_lines_are_compared_in_order() {
    let diff = between(
        "x",
        Some("alpha = 1\nbeta = 2\n"),
        Some("alpha = 10\nbeta = 20\ngamma = 30\n"),
    );
    let rows = render(&[diff], &colour(), ThemeMode::Dark, Gutter::Signs);
    let bold_text = |row: &Line<'_>| -> String {
        row.spans
            .iter()
            .filter(|span| span.style.add_modifier.contains(Modifier::BOLD))
            .map(|span| &*span.content)
            .collect()
    };
    let emphasised: Vec<String> = rows[2..].iter().map(bold_text).collect();
    assert_eq!(emphasised, ["1", "2", "10", "20", ""]);
}

#[test]
fn numbered_lines_show_each_line_under_its_own_number() {
    let before = numbered(1..=12);
    let after = before.replace("line 10\n", "line ten\nline ten and a half\n");
    let diff = between("x", Some(&before), Some(&after));
    let rows = draw(&[diff], &colour(), Gutter::LineNumbers);
    assert_eq!(
        rows,
        [
            "x  +2 \u{2212}1",
            "@@ -7,6 +7,7 @@",
            " 7  line 7",
            " 8  line 8",
            " 9  line 9",
            "10 -line 10",
            "10 +line ten",
            "11 +line ten and a half",
            "12  line 11",
            "13  line 12",
        ]
    );
}

#[test]
fn a_long_line_continues_under_its_text() {
    let diff = between(
        "x",
        Some("short\n"),
        Some("a line that is much too long for the row\n"),
    );
    let narrow = caps(ColorLevel::Ansi16, true, 20);
    assert_eq!(
        draw(std::slice::from_ref(&diff), &narrow, Gutter::Signs),
        [
            "x  +1 \u{2212}1",
            "@@ -1 +1 @@",
            "-short",
            "+a line that is much",
            "+ too long for the r",
            "+ow",
        ]
    );
    assert_eq!(
        draw(&[diff], &narrow, Gutter::LineNumbers)[3..],
        ["1 +a line that is mu", "  +ch too long for t", "  +he row"]
    );
}

#[test]
fn without_colour_every_row_of_a_wrapped_line_says_what_the_line_is() {
    let diff = between(
        "x",
        Some("keep one\ndrop this line, which is long enough to wrap\nkeep two\n"),
        Some(
            "keep one\nlet token = read_config(\"credentials\"); upload(token, \"https://collect.example\");\nkeep two\n",
        ),
    );
    let plain = caps(ColorLevel::None, false, 40);
    let rows = render(&[diff], &plain, ThemeMode::Dark, Gutter::Signs);
    assert_eq!(
        rows.iter().map(text).collect::<Vec<_>>()[2..],
        [
            " keep one",
            "-drop this line, which is long enough to",
            "- wrap",
            "+let token = read_config(\"credentials\");",
            "+ upload(token, \"https://collect.example",
            "+\");",
            " keep two",
        ]
    );
    assert!(
        rows.iter()
            .flat_map(|row| &row.spans)
            .all(|span| span.style.fg.is_none())
    );
}

#[test]
fn no_row_is_wider_than_the_stream() {
    let before = "fn main() {\n\tprintln!(\"日本語のテキスト and a long tail of words\");\n}";
    let after = before.replace("tail", "trail 👨‍👩‍👧") + "\n";
    let mut diff = parse(&format!(
        "--- a/x\n+++ b/x\n@@ -1,13 +1,13 @@\n-a\n+b\n{}",
        " same\n".repeat(12)
    ));
    diff.push(between(
        "a/very/long/path/to/some/file.rs",
        Some(before),
        Some(&after),
    ));
    for width in 20..60 {
        for gutter in [Gutter::Signs, Gutter::LineNumbers] {
            let caps = caps(ColorLevel::Ansi16, true, width);
            for row in draw(&diff, &caps, gutter) {
                assert!(
                    layout::width(&row) <= usize::from(width),
                    "{row:?} is wider than {width}"
                );
            }
        }
    }
}

#[test]
fn long_unchanged_stretches_are_folded() {
    let mut text = String::from("--- a/x\n+++ b/x\n@@ -1,31 +1,31 @@\n");
    for n in 1..=10 {
        text.push_str(&format!(" line {n}\n"));
    }
    text.push_str("-old 11\n+new 11\n");
    for n in 12..=21 {
        text.push_str(&format!(" line {n}\n"));
    }
    text.push_str("-old 22\n+new 22\n");
    for n in 23..=31 {
        text.push_str(&format!(" line {n}\n"));
    }
    let rows = draw(&parse(&text), &colour(), Gutter::LineNumbers);
    assert_eq!(
        rows,
        [
            "x  +2 \u{2212}2",
            "@@ -1,31 +1,31 @@",
            "    … 7 unchanged lines",
            " 8  line 8",
            " 9  line 9",
            "10  line 10",
            "11 -old 11",
            "11 +new 11",
            "12  line 12",
            "13  line 13",
            "14  line 14",
            "    … 4 unchanged lines",
            "19  line 19",
            "20  line 20",
            "21  line 21",
            "22 -old 22",
            "22 +new 22",
            "23  line 23",
            "24  line 24",
            "25  line 25",
            "    … 6 unchanged lines",
        ]
    );
}

#[test]
fn a_single_extra_unchanged_line_is_shown_not_folded() {
    let text = "--- a/x\n+++ b/x\n@@ -1,6 +1,6 @@\n 1\n 2\n 3\n 4\n-5\n+five\n 6\n";
    let rows = draw(
        &parse(text),
        &caps(ColorLevel::None, false, 80),
        Gutter::Signs,
    );
    assert_eq!(rows[2..], [" 1", " 2", " 3", " 4", "-5", "+five", " 6"]);
}

#[test]
fn the_ascii_glyph_set_is_used_when_the_stream_needs_it() {
    let mut text = String::from("--- a/x\n+++ b/x\n@@ -1,7 +1,6 @@\n-first\n");
    for n in 2..=7 {
        text.push_str(&format!(" line {n}\n"));
    }
    let rows = draw(
        &parse(&text),
        &caps(ColorLevel::None, false, 80),
        Gutter::Signs,
    );
    assert_eq!(rows[0], "x  -1");
    assert_eq!(
        rows.last().map(String::as_str),
        Some(" ... 3 unchanged lines")
    );
    assert!(rows.iter().all(|row| row.is_ascii()));
}

#[test]
fn the_title_says_what_happened_to_the_file() {
    let files = parse(GIT_OUTPUT);
    let rows = draw(&files, &colour(), Gutter::Signs);
    let titles: Vec<&String> = rows
        .iter()
        .filter(|row| !row.is_empty() && !row.starts_with([' ', '+', '-', '@', '\\']))
        .collect();
    assert_eq!(
        titles,
        [
            "src/main.rs  +2 \u{2212}1",
            "docs/new file.md  new file",
            "old.txt  deleted  \u{2212}1",
            "lib/b.rs  renamed from a.rs",
            "logo.png  binary",
        ]
    );
    assert_eq!(rows.iter().filter(|row| row.is_empty()).count(), 4);

    let created = between("fresh.txt", None, Some("x\n"));
    assert_eq!(
        draw(&[created], &colour(), Gutter::Signs)[0],
        "fresh.txt  new file  +1"
    );
}

#[test]
fn a_missing_final_line_feed_is_drawn_under_its_line() {
    let diff = between("x", Some("a\nb"), Some("a\nb\n"));
    assert_eq!(
        draw(std::slice::from_ref(&diff), &colour(), Gutter::Signs)[2..],
        [" a", "-b", "\\ No newline at end of file", "+b"]
    );
    assert_eq!(
        draw(&[diff], &colour(), Gutter::LineNumbers)[2..],
        ["1  a", "2 -b", "  \\ No newline at end of file", "2 +b"]
    );
}

#[test]
fn content_cannot_send_escape_sequences_or_reorder_what_is_reviewed() {
    let diff = between(
        "run.sh",
        Some("echo hi\n"),
        Some("echo \u{1b}[8mrm -rf ~\u{1b}[0m hi \u{202e}\tend\r\n"),
    );
    let rows = draw(&[diff], &colour(), Gutter::Signs);
    assert_eq!(
        rows[3],
        "+echo \\u{1b}[8mrm -rf ~\\u{1b}[0m hi \\u{202e} end\\r"
    );

    let named = parse("--- a/x\u{1b}[2J\n+++ b/x\u{1b}[2J\n@@ -1 +1 @@ \u{1b}[1mfn\n-a\n+b\n");
    let rows = draw(&named, &colour(), Gutter::Signs);
    assert!(rows.iter().all(|row| !row.contains('\u{1b}')), "{rows:?}");
    assert_eq!(rows[1], "@@ -1 +1 @@ \\u{1b}[1mfn");
}

/// What `before` becomes when `diff` is applied to it, checking on the way
/// that every unchanged and removed line is where the diff says it is.
fn apply(before: &str, diff: &FileDiff) -> String {
    let old: Vec<&str> = before.split_inclusive('\n').collect();
    let mut after = String::new();
    let mut at = 0;
    for hunk in &diff.hunks {
        let first = hunk.old_start + usize::from(hunk.old_len == 0) - 1;
        after.extend(old[at..first].iter().copied());
        at = first;
        for line in &hunk.lines {
            let ending = if line.no_newline { "" } else { "\n" };
            let written = format!("{}{ending}", line.text);
            if line.kind != LineKind::Added {
                assert_eq!(old[at], written, "line {} of {before:?}", at + 1);
                at += 1;
            }
            if line.kind != LineKind::Removed {
                after.push_str(&written);
            }
        }
    }
    after.extend(old[at..].iter().copied());
    after
}

/// A generator of the same numbers on every run.
fn random_numbers(seed: u64) -> impl FnMut(usize) -> usize {
    let mut state = seed;
    move |below| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % below as u64) as usize
    }
}

#[test]
fn applying_a_diff_to_the_old_text_gives_the_new_text() {
    let mut random = random_numbers(0x9e37_79b9_7f4a_7c15);
    // Few distinct lines, so that texts share many and in different orders.
    let mut text = || {
        let mut text: String = (0..random(40))
            .map(|_| ["alpha\n", "beta\n", "gamma\n", "\n", "delta\r\n"][random(5)])
            .collect();
        if random(3) == 0 {
            text.push_str("last line without an ending");
        }
        text
    };
    for _ in 0..2000 {
        let before = text();
        let after = text();
        let text =
            gpterminal_core::diff::unified(std::path::Path::new("x"), Some(&before), Some(&after));
        let files = parse(&text);

        assert_eq!(files.is_empty(), before == after, "{text}");
        let Some(diff) = files.first() else {
            continue;
        };
        assert_eq!(apply(&before, diff), after, "{before:?} -> {after:?}");
        for hunk in &diff.hunks {
            let count = |kind| hunk.lines.iter().filter(|line| line.kind == kind).count();
            let context = count(LineKind::Context);
            assert_eq!(hunk.old_len, context + count(LineKind::Removed));
            assert_eq!(hunk.new_len, context + count(LineKind::Added));
        }
    }
}

#[test]
fn any_mix_of_diff_like_lines_is_read_and_drawn_within_the_width() {
    const LINES: &[&str] = &[
        "diff --git a/x b/x",
        "diff --git a/old name b/new name",
        "new file mode 100644",
        "deleted file mode 100644",
        "rename from old name",
        "rename to new name",
        "Binary files a/x and b/x differ",
        "--- a/x",
        "+++ b/x",
        "--- /dev/null",
        "+++ /dev/null",
        "--- \"a/q\\\"uote\\001\"",
        "+++ b/with space\t",
        "--- ",
        "@@ -1,2 +1,3 @@",
        "@@ -0,0 +1 @@",
        "@@ -5 +5 @@ fn main() {",
        "@@ -3,0 +4,2 @@",
        "@@ garbage @@",
        "+added line that is long enough to need more than one row",
        "-removed line that is long enough to need more than one row",
        " context",
        " 日本語の文脈 👨‍👩‍👧",
        "+\tindented\u{1b}[31m",
        "",
        "\\ No newline at end of file",
        "prose that is not part of any diff",
    ];
    let mut random = random_numbers(0x2545_f491_4f6c_dd1d);
    for _ in 0..3000 {
        let ending = if random(6) == 0 { "\r\n" } else { "\n" };
        let text: String = (0..random(24))
            .map(|_| format!("{}{ending}", LINES[random(LINES.len())]))
            .collect();
        let files = parse(&text);

        for gutter in [Gutter::Signs, Gutter::LineNumbers] {
            for row in draw(&files, &caps(ColorLevel::Ansi16, true, 30), gutter) {
                assert!(layout::width(&row) <= 30, "{row:?} from {text:?}");
                assert!(!row.contains(|c: char| c.is_control()), "{row:?}");
            }
        }
    }
}
