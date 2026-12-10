use crate::markdown::render;
use crate::markdown::tests::{EVERYTHING, caps};

use super::*;

/// Documents chosen for the places where a piece of text changes what the
/// text before it means.
const DOCUMENTS: &[&str] = &[
    EVERYTHING,
    "one paragraph and no line ending",
    "- a\n--foo\n",
    "- a\n*bold* text\n",
    "1. a\n2.5 is a number\n- x\n",
    "- a\n- b\n\n- c\n\n  para in c\n\n      indented code in c\n- d\n\ntext\n",
    "1. one\n2. two\n3. three\n\n   ```py\n   x = 1\n   ```\n4. four\n",
    "* a\n* b\n- other list\n+ third\n",
    "2. two\n2. numbered on from the first\n\n9. so is this\n",
    "  ```\n\ta tab reaches past the indentation\n \tand so does this\n   three spaces\n  ```\n",
    "- a\n-\n- c\n-",
    "```\nunclosed\n  code",
    "```rust\n/* open\n",
    "text\n```rust\nfn x() {}\n```\nmore text right after\n",
    "   ```js\n   let a = 1;\n     indented\n ```\n\n~~~\n``` not a close\n~~~~\n",
    "````md\n```\ninner\n```\n````\nafter\n",
    "```\n``\n`\n\n```\n```\nsecond\n```",
    "```\n```\n\n```rust\n```\nbetween two empty blocks\n",
    "[def]: https://d.example\n\nuse [def] here\n\nand [Def] again\n",
    "Title\n=====\n\npara\n---\n\n* * *\n",
    "> quote\ncontinued lazily\n\n> another\n> ```\n> quoted code\n",
    "| a | b |\n|---|---|\n| 1 | 2 |\nstill a row | yes\n\nafter\n",
    "a\r\n\r\n```\r\ncode\r\n\r\nmore\r\n```\r\n\r\n- x\r\n- y\r\n",
    "text with a hard break  \nnext\n\n\n\n# heading\n",
    "<div>\nhtml block\n</div>\n\npara\n",
    "日本語のテキスト\n\n- 項目一\n- 項目二 👨‍👩‍👧\n\n```\n日本語\n```\n",
    // Text right under a definition is the rest of the definition's
    // paragraph, whatever it would be on its own.
    "See [a].\n\n[a]: https://example.com/a\n    still the same paragraph\n\nnext\n",
    "[docs]: https://example.com\n    see the docs\n\nnext\n",
    "[docs]: https://example.com\n10. ten and then some more words that wrap around\n\nnext\n",
    "[docs]: https://example.com\n-\nx\n\nnext\n",
    "[a]: one\n```\ncode\n```\n[b]: two\n- item [a]\n- [b]\n[c]: three\n> [c]\n",
    // Definitions that come after their use.
    "See [the docs][1] and [the spec][spec] for more.\n\nMore text here.\n\n[1]: https://example.com/docs\n[spec]: https://example.com/spec\n",
    "See [the *docs*][1], ![chart][c], [short] and [coll][].\n\n[1]: u1\n[c]: u2 \"Title\"\n[Short]:   u3\n[coll]:\n  u4\n\n[again][1] and [short]\n",
    "- item with [a] in it\n\n  ```\n  code\n  ```\n\n  [a]: https://a.example\n- next [a]\n\n> quote [b]\n>\n> [b]: https://b.example\n> more [b]\n",
    "[x] first\n\n[x]: one\n\n[x] then\n\n[x]: two\n\n[x] last\n",
    "use [b] and [c]\n\n```\n```\n[b]: https://b.example\n   \n[c]: https://c.example\ntext under it\n",
    "use [a]\n\n[a]: one\n[a]: two\ntext\n\n[x]: y\n[a]: three\n    more\n",
    // Carriage returns alone as line endings.
    "first\r\rsecond\nthird\n\nfourth\n",
    "- a\r- b\n- c\n",
    "para\n\n- a\r- b\r- c\n\ntail\n",
    "```\rcode\r\rmore\r```\rafter\r",
    // Where the parser's reading of a fence is not the obvious one.
    "```\nx\n```\t\ny\n",
    "```\nx\n``` \t\ny\n",
    "~~~\nx\n~~~\t\ny\n",
    "```\nx\n  ",
    "```\n  ",
    "```\nx\n\n ",
    "```\nx\n    ",
    "  ```\n  x\n   ",
    // Blocks that are open inside other blocks.
    "1. Replace the function:\n\n   ```rust\n   fn a() {\n       b();\n\n   }\n   ```\n\n   Then run it.\n2. Done\n",
    "> quote\n>\n> ```sh\n> echo one\n> echo two\n> ```\n>\n> - item\n>   more\n> - item two\n\nafter\n",
    "- a\n\n  > quoted in an item\n  >\n  > 1. numbered\n  >\n  >        indented code\n  >\n  >    back in the item\n\n  last paragraph\n",
    "<!-- never closed\nline one\n\nline two\n",
    "<div>\n\n<!--\nopen\n-->\n\ntext\n",
    "> > > > > > > > > > > > deep quote words\n- - - - - - - - - - deep item words\n",
];

/// The lines a stream makes final when `source` reaches it in `pieces`.
fn streamed<'a>(pieces: impl Iterator<Item = &'a str>, width: u16) -> Vec<Line<'static>> {
    let mut stream = MarkdownStream::new(&caps(width), ThemeMode::Dark);
    let mut lines = Vec::new();
    for piece in pieces {
        lines.extend(stream.push(piece));
    }
    lines.extend(stream.finish());
    lines
}

/// `source` cut every `size` characters.
fn pieces(source: &str, size: usize) -> impl Iterator<Item = &str> {
    let mut rest = source;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let cut = rest
            .char_indices()
            .nth(size)
            .map_or(rest.len(), |(at, _)| at);
        let (piece, tail) = rest.split_at(cut);
        rest = tail;
        Some(piece)
    })
}

fn texts(lines: &[Line<'_>]) -> Vec<String> {
    lines
        .iter()
        .map(|line| line.spans.iter().map(|span| &*span.content).collect())
        .collect()
}

#[test]
fn however_the_text_is_cut_the_final_lines_are_those_of_the_whole_document() {
    for source in DOCUMENTS {
        for width in [80, 24] {
            let whole = render(source, &caps(width), ThemeMode::Dark);
            for size in [1, 2, 3, 5, 8, 13, 64, usize::MAX] {
                let lines = streamed(pieces(source, size), width);
                assert_eq!(
                    texts(&lines),
                    texts(&whole),
                    "{source:?} in pieces of {size} at width {width}"
                );
                assert_eq!(lines, whole, "{source:?} in pieces of {size}");
            }
            let by_line = streamed(source.split_inclusive('\n'), width);
            assert_eq!(by_line, whole, "{source:?} line by line");
        }
    }
}

#[test]
fn at_every_moment_final_lines_and_tail_are_the_document_so_far() {
    for source in DOCUMENTS {
        let mut stream = MarkdownStream::new(&caps(40), ThemeMode::Dark);
        let mut lines = Vec::new();
        for (at, c) in source.char_indices() {
            lines.extend(stream.push(c.encode_utf8(&mut [0; 4])));
            let so_far = &source[..at + c.len_utf8()];
            // Fence characters that open a line of an open code block are
            // held back, on purpose, until it is known what they are.
            let held_back = matches!(
                &stream.state,
                State::Code(fence) if !stream.pending.is_empty() && fence.may_close(&stream.pending)
            );
            if held_back {
                continue;
            }
            // A carriage return at the very end may be the first half of
            // a line ending, so it is not one yet.
            let known = so_far.strip_suffix('\r').unwrap_or(so_far);
            let shown = [lines.as_slice(), stream.tail()].concat();
            assert_eq!(
                texts(&shown),
                texts(&render(known, &caps(40), ThemeMode::Dark)),
                "after {so_far:?}"
            );
        }
    }
}

#[test]
fn a_block_is_final_once_a_complete_line_starts_the_next() {
    let mut stream = MarkdownStream::new(&caps(40), ThemeMode::Dark);

    assert_eq!(stream.push("First para"), []);
    assert_eq!(texts(stream.tail()), ["First para"]);

    assert_eq!(stream.push("graph.\n\nSecond"), []);
    assert_eq!(texts(stream.tail()), ["First paragraph.", "", "Second"]);

    assert_eq!(texts(&stream.push(" one.\n")), ["First paragraph."]);
    assert_eq!(texts(stream.tail()), ["", "Second one."]);

    assert_eq!(texts(&stream.finish()), ["", "Second one."]);
    assert_eq!(stream.tail(), []);
}

#[test]
fn an_unfinished_line_makes_nothing_final() {
    let mut stream = MarkdownStream::new(&caps(40), ThemeMode::Dark);
    // `-` looks like the next item until the rest of the line shows it is
    // text that continues the first.
    assert_eq!(stream.push("- a\n-"), []);
    assert_eq!(texts(stream.tail()), ["• a", "•"]);
    assert_eq!(stream.push("-b\n"), []);
    assert_eq!(texts(stream.tail()), ["• a --b"]);
}

#[test]
fn list_items_are_final_one_by_one() {
    let mut stream = MarkdownStream::new(&caps(40), ThemeMode::Dark);

    assert_eq!(texts(&stream.push("Steps:\n\n1. one\n2. tw")), ["Steps:"]);
    assert_eq!(texts(stream.tail()), ["", "1. one", "2. tw"]);
    assert_eq!(texts(&stream.push("o\n")), ["", "1. one"]);
    assert_eq!(texts(stream.tail()), ["2. two"]);

    assert_eq!(texts(&stream.push("\n3. three\n")), ["2. two"]);
    assert_eq!(texts(stream.tail()), ["", "3. three"]);

    assert_eq!(texts(&stream.push("\nAfter.\n")), ["", "3. three"]);
    assert_eq!(texts(&stream.finish()), ["", "After."]);
}

#[test]
fn a_numbered_list_counts_on_across_items_already_final() {
    let lines = streamed(["7. a\n", "1. b\n", "1. c\n"].into_iter(), 40);
    assert_eq!(texts(&lines), ["7. a", "8. b", "9. c"]);
}

#[test]
fn code_is_final_line_by_line() {
    let mut stream = MarkdownStream::new(&caps(40), ThemeMode::Dark);

    assert_eq!(
        texts(&stream.push("Look:\n\n```rust\nfn a() {\n    /* st")),
        ["Look:", "", "│ fn a() {"]
    );
    assert_eq!(texts(stream.tail()), ["│     /* st"]);

    let lines = stream.push("art\n       end */ let x = 1;\n}");
    assert_eq!(
        texts(&lines),
        ["│     /* start", "│        end */ let x = 1;"]
    );
    // The comment opened on one line is still open on the next.
    let dim = ratatui::style::Style::new().add_modifier(ratatui::style::Modifier::DIM);
    assert_eq!(lines[1].spans[1].style, dim);
    assert_eq!(texts(stream.tail()), ["│ }"]);

    assert_eq!(texts(&stream.push("\n```\nAfter")), ["│ }"]);
    assert_eq!(texts(stream.tail()), ["", "After"]);
}

#[test]
fn the_start_of_a_closing_fence_is_not_shown_as_code() {
    let mut stream = MarkdownStream::new(&caps(40), ThemeMode::Dark);
    stream.push("```\ncode\n");
    for piece in ["`", "`", "`"] {
        assert_eq!(stream.push(piece), []);
        assert_eq!(stream.tail(), [], "after {piece:?}");
    }
    assert_eq!(stream.push("\n"), []);
    assert_eq!(texts(&stream.push("text\n\n")), Vec::<String>::new());
    assert_eq!(texts(&stream.finish()), ["", "text"]);
}

#[test]
fn backticks_that_turn_out_to_be_code_are_shown() {
    let mut stream = MarkdownStream::new(&caps(40), ThemeMode::Dark);
    stream.push("```\n``");
    assert_eq!(stream.tail(), []);
    stream.push("x");
    assert_eq!(texts(stream.tail()), ["│ ``x"]);
}

#[test]
fn a_line_ending_split_between_pieces_is_one_line_ending() {
    let lines = streamed(
        ["```\r", "\ncode\r", "\nmore\r", "\n```\r", "\n"].into_iter(),
        40,
    );
    assert_eq!(texts(&lines), ["│ code", "│ more"]);
}

/// The longest tail a stream shows while `source` reaches it in small
/// pieces, and the number of lines it makes final.
fn longest_tail(source: &str) -> (usize, usize) {
    let mut stream = MarkdownStream::new(&caps(60), ThemeMode::Dark);
    let (mut longest, mut final_lines) = (0, 0);
    for piece in pieces(source, 7) {
        final_lines += stream.push(piece).len();
        longest = longest.max(stream.tail().len());
    }
    (longest, final_lines + stream.finish().len())
}

#[test]
fn the_tail_stays_short_inside_lists_quotes_and_raw_html() {
    let code: String = (1..=120)
        .map(|n| format!("   let line_{n} = {n};\n"))
        .collect();
    let step = format!("1. Replace the function:\n\n   ```rust\n{code}   ```\n\n   Then run it.\n");
    assert_eq!(longest_tail(&step), (2, 1 + 1 + 120 + 1 + 1));

    let quote: String = (1..=80)
        .map(|n| format!("> Paragraph {n} of the quote.\n>\n"))
        .collect();
    // The paragraph before the one being written is final once the first
    // line of that one is complete.
    assert_eq!(longest_tail(&quote), (4, 80 * 2 - 1));

    let nested: String = (1..=50)
        .map(|n| format!("  - nested item {n}\n    > with a quote\n"))
        .collect();
    let (longest, _) = longest_tail(&format!("- outer\n{nested}"));
    assert!(longest <= 3, "{longest}");

    let comment: String = (1..=200).map(|n| format!("line {n}\n")).collect();
    assert_eq!(
        longest_tail(&format!("<!-- never closed\n{comment}")),
        (1, 201)
    );
}

#[test]
fn a_table_stays_in_the_tail_until_it_ends() {
    let mut stream = MarkdownStream::new(&caps(60), ThemeMode::Dark);
    assert_eq!(stream.push("| a | b |\n|---|---|\n| 1 | 2 |\n"), []);
    assert_eq!(texts(stream.tail()), ["a  b", "1  2"]);
    // A later row can widen every row before it.
    assert_eq!(stream.push("| three | 4 |\n"), []);
    assert_eq!(texts(stream.tail()), ["a      b", "1      2", "three  4"]);
    assert_eq!(
        texts(&stream.push("\nAfter.\n")),
        ["a      b", "1      2", "three  4"]
    );
}

#[test]
fn a_block_inside_an_item_is_final_once_the_next_block_begins() {
    let mut stream = MarkdownStream::new(&caps(40), ThemeMode::Dark);

    assert_eq!(
        texts(&stream.push("Steps:\n\n1. Open the file:\n")),
        ["Steps:"]
    );
    assert_eq!(texts(stream.tail()), ["", "1. Open the file:"]);

    // The fence ends the paragraph before it.
    assert_eq!(
        texts(&stream.push("\n   ```sh\n")),
        ["", "1. Open the file:"]
    );
    assert_eq!(stream.tail(), []);

    assert_eq!(texts(&stream.push("   cat a\n   ca")), ["", "   │ cat a"]);
    assert_eq!(texts(stream.tail()), ["   │ ca"]);

    assert_eq!(texts(&stream.push("t b\n   ```\n")), ["   │ cat b"]);
    assert_eq!(texts(&stream.push("2. Close it.\n")), Vec::<String>::new());
    assert_eq!(texts(stream.tail()), ["2. Close it."]);
    assert_eq!(texts(&stream.finish()), ["2. Close it."]);
}

#[test]
fn code_gets_its_colours_when_its_line_is_complete() {
    use ratatui::style::{Color, Style};
    let keyword = Style::new().fg(Color::Magenta);
    for (open, indent) in [("```rust\n", ""), ("- item\n\n  ```rust\n", "  ")] {
        let mut stream = MarkdownStream::new(&caps(40), ThemeMode::Dark);
        stream.push(open);
        stream.push(&format!("{indent}let x"));
        let unfinished = stream.tail().last().expect("the unfinished line");
        assert!(
            unfinished.spans.iter().all(|span| span.style.fg.is_none()),
            "{unfinished:?}"
        );
        let lines = stream.push(" = 1;\n");
        let complete = lines.last().expect("the complete line");
        assert!(
            complete
                .spans
                .iter()
                .any(|span| span.content == "let" && span.style == keyword),
            "{complete:?}"
        );
    }
}

#[test]
fn each_line_of_code_goes_through_its_grammar_once() {
    let code: String = (1..=150)
        .map(|n| format!("let line_{n} = {n};\n"))
        .collect();
    let indented: String = code.lines().map(|line| format!("   {line}\n")).collect();
    for source in [
        format!("```rust\n{code}```\n\nAfter.\n"),
        format!("1. A step:\n\n   ```rust\n{indented}   ```\n2. Next\n"),
        format!("> ```rust\n{}", code.replace("let", "> let")),
    ] {
        let before = crate::highlight::grammar_runs();
        let mut stream = MarkdownStream::new(&caps(60), ThemeMode::Dark);
        for piece in pieces(&source, 4) {
            stream.push(piece);
        }
        stream.finish();
        assert_eq!(
            crate::highlight::grammar_runs() - before,
            150,
            "{source:.40}"
        );
    }
}

#[test]
fn a_definition_that_arrives_after_its_use_is_shown_when_it_arrives() {
    let mut stream = MarkdownStream::new(&caps(60), ThemeMode::Dark);
    assert_eq!(
        texts(&stream.push("See [the docs][1] and [spec].\n\nMore.\n\n")),
        ["See [the docs][1] and [spec]."]
    );
    assert_eq!(
        texts(&stream.push("[1]: https://example.com/docs\n")),
        ["", "More.", "", "[1]: https://example.com/docs"]
    );
    assert_eq!(stream.push("[spec]: https://example.com/sp"), []);
    assert_eq!(texts(stream.tail()), ["[spec]: https://example.com/sp"]);
    assert_eq!(
        texts(&stream.push("ec\n\nNow [spec] has one.\n")),
        ["[spec]: https://example.com/spec"]
    );
    assert_eq!(
        texts(&stream.finish()),
        ["", "Now spec (https://example.com/spec) has one."]
    );
}

#[test]
fn a_carriage_return_is_a_line_ending_once_no_line_feed_follows_it() {
    let mut stream = MarkdownStream::new(&caps(40), ThemeMode::Dark);
    assert_eq!(stream.push("one\r"), []);
    assert_eq!(stream.push("\r"), []);
    // The second one shows the first was a line ending by itself.
    assert_eq!(texts(stream.tail()), ["one"]);
    assert_eq!(stream.push("two\r"), []);
    assert_eq!(texts(&stream.push("\nthree\r")), ["one"]);
    assert_eq!(texts(&stream.finish()), ["", "two three"]);
}

#[test]
fn the_tail_stays_short_in_long_code_and_long_lists() {
    let code: String = (1..=200)
        .map(|n| format!("let line_{n} = {n};\n"))
        .collect();
    let list: String = (1..=100).map(|n| format!("- item number {n}\n")).collect();
    let source = format!("Intro.\n\n```rust\n{code}```\n\n{list}");

    let mut stream = MarkdownStream::new(&caps(60), ThemeMode::Dark);
    let mut final_lines = 0;
    for piece in pieces(&source, 7) {
        final_lines += stream.push(piece).len();
        assert!(stream.tail().len() <= 3, "{:?}", texts(stream.tail()));
    }
    final_lines += stream.finish().len();
    assert_eq!(final_lines, 1 + 1 + 200 + 1 + 100);
}

#[test]
fn a_definition_is_remembered_after_its_source_is_final() {
    let mut stream = MarkdownStream::new(&caps(60), ThemeMode::Dark);
    stream.push("[docs]: https://docs.example\n\nFirst.\n\nSecond.\n\n");
    // The definition's own line is no longer among the text being read.
    assert_eq!(stream.pending, "Second.\n\n");
    stream.push("See [docs].\n");
    assert_eq!(
        texts(&stream.finish()),
        ["", "See docs (https://docs.example)."]
    );
}

#[test]
fn a_definition_still_being_written_is_not_remembered() {
    let mut stream = MarkdownStream::new(&caps(60), ThemeMode::Dark);
    // After the first push the address reads `https://d`.
    let mut lines = stream.push("Intro.\n\n[d]: https://d");
    lines.extend(stream.push("ocs.example\n\nSee [d].\n\nEnd.\n"));
    lines.extend(stream.finish());
    assert_eq!(
        texts(&lines),
        ["Intro.", "", "See d (https://docs.example).", "", "End."]
    );
}

#[test]
fn a_finished_stream_starts_the_next_document_from_nothing() {
    let mut stream = MarkdownStream::new(&caps(40), ThemeMode::Dark);
    stream.push("[a]: https://a.example\n\n- one\n- two\n\n```\nopen");
    stream.finish();

    let mut lines = stream.push("Fresh [a].\n\n- item\n");
    lines.extend(stream.finish());
    assert_eq!(texts(&lines), ["Fresh [a].", "", "• item"]);
}

/// Lines that open, continue, interrupt or close the blocks of a document.
const LINES: &[&str] = &[
    "",
    "",
    "# heading",
    "plain text",
    "a line of text that is long enough to need wrapping at the width",
    "`code` and **bold** and *open emphasis",
    "trailing spaces  ",
    "backslash\\",
    "- item",
    "- item two",
    "  - nested",
    "  continuation",
    "    indented four",
    "\ttabbed",
    "* star",
    "+ plus",
    "-",
    "--",
    "---",
    "===",
    "***",
    "1. one",
    "2. two",
    "10) ten",
    "- [ ] task",
    "> quote",
    "> - quoted item",
    ">",
    "```",
    "```rust",
    "  ```",
    "~~~",
    "   ~~~~",
    "``",
    "let x = 1; // note",
    "| a | b |",
    "|---|---|",
    "| 1 | 2 |",
    "<div>",
    "</div>",
    "one<br>two",
    "日本語のテキスト 👨‍👩‍👧",
    "[a]: https://a.example",
    "[b]: https://b.example \"Title\"",
    "[c]:",
    "see [a] and [text][b]",
    "[c][] and [nowhere] and ![img][a]",
    "  ```",
    "  code in an item",
    "1. step",
    "   ```rust",
    "   let x = 1;",
    "   ```",
    "> ```",
    "> code",
    "> [a]: https://quoted.example",
    "<!--",
    "-->",
    "> > > > > > > > > > > > deep",
    "- - - - - - - - - - deep",
];

#[test]
fn documents_put_together_at_random_stream_as_they_render() {
    // A fixed seed: the same two thousand documents on every run.
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let mut random = |below: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % below as u64) as usize
    };
    for _ in 0..2000 {
        let ending = ["\n", "\n", "\n", "\n", "\r\n", "\r"][random(6)];
        let mut source = String::new();
        for _ in 0..2 + random(12) {
            source.push_str(LINES[random(LINES.len())]);
            source.push_str(ending);
        }
        if random(3) == 0 {
            source.truncate(source.trim_end().len());
        }
        let width = [24, 80][random(2)];
        let whole = render(&source, &caps(width), ThemeMode::Dark);
        for row in texts(&whole) {
            assert!(
                crate::layout::width(&row) <= usize::from(width),
                "{row:?} of {source:?} is wider than {width}"
            );
            assert_eq!(row.trim_end(), row, "{source:?}");
            assert!(!row.contains(|c: char| c.is_control()), "{row:?}");
        }

        let mut stream = MarkdownStream::new(&caps(width), ThemeMode::Dark);
        let mut lines = Vec::new();
        let mut rest = source.as_str();
        while !rest.is_empty() {
            let size = 1 + random(9);
            let cut = rest
                .char_indices()
                .nth(size)
                .map_or(rest.len(), |(at, _)| at);
            lines.extend(stream.push(&rest[..cut]));
            rest = &rest[cut..];
        }
        lines.extend(stream.finish());
        assert_eq!(texts(&lines), texts(&whole), "{source:?}");
        assert_eq!(lines, whole, "{source:?}");
    }
}
