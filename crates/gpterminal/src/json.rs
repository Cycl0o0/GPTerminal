//! Every JSON document a command prints on standard output.
//!
//! A serialiser writes DEL, the C1 controls, the line and paragraph
//! separators and the characters that reorder or hide text as they are:
//! valid JSON, but a terminal acts on them, and the printer would respell
//! them as `\u{2028}`, which no JSON parser takes. Here each is written as
//! its JSON escape, ` `, before the document reaches the printer, so a
//! parser gives the character back and the terminal never sees it. In a
//! valid document such a character can only stand inside a string, where
//! the escape is always allowed.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::io;

use gpterminal_ui::Printer;
use serde::Serialize;

/// Prints `value` as an indented JSON document.
pub(crate) fn print(out: &Printer<'_>, value: &impl Serialize) -> anyhow::Result<()> {
    Ok(print_document(out, &serde_json::to_string_pretty(value)?)?)
}

/// Prints a JSON document that is already text (a file, a provider's
/// answer, a report's own serialisation), ending in one line break. Its
/// layout is kept; only what stands inside its strings can change
/// spelling, never value.
pub(crate) fn print_document(out: &Printer<'_>, document: &str) -> io::Result<()> {
    // Outside a string a carriage return is white space, and a raw one
    // cannot stand inside: as a line break it is the same document.
    let lines = document
        .trim_end_matches(['\r', '\n'])
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    out.fragment(&escaped(&lines))?;
    out.fragment("\n")
}

/// `document` with every character that drives a terminal or reorders or
/// hides text written as a JSON escape. Line feeds and tabs are the
/// document's layout and stay.
fn escaped(document: &str) -> Cow<'_, str> {
    if !document.chars().any(needs_escape) {
        return Cow::Borrowed(document);
    }
    let mut written = String::with_capacity(document.len() + 16);
    for c in document.chars() {
        if needs_escape(c) {
            for unit in c.encode_utf16(&mut [0; 2]) {
                // Writing to a `String` cannot fail.
                let _ = write!(written, "\\u{unit:04x}");
            }
        } else {
            written.push(c);
        }
    }
    Cow::Owned(written)
}

/// The controls, the bidirectional marks, embeddings, overrides and
/// isolates, the line and paragraph separators, and the zero-width
/// characters. This covers everything the printer respells, so the
/// document passes through it unchanged.
fn needs_escape(c: char) -> bool {
    !matches!(c, '\n' | '\t')
        && (c.is_control()
            || matches!(
                c,
                '\u{061c}'
                    | '\u{200b}'..='\u{200f}'
                    | '\u{2028}'..='\u{202e}'
                    | '\u{2060}'..='\u{2069}'
                    | '\u{feff}'
            ))
}

#[cfg(test)]
mod tests {
    use gpterminal_ui::{Capture, ansi};

    use super::*;

    /// A line separator, a bidirectional override, a control character and
    /// a line break, in one string.
    const HAZARDS: &str = "line \u{2028} override \u{202e} del \u{7f} break \n end";

    #[test]
    fn a_value_holding_separators_overrides_and_controls_prints_as_json_that_parses_back() {
        let capture = Capture::plain();
        let value = serde_json::json!({
            "text": HAZARDS,
            "more": ["c1 \u{85} isolate \u{2068} mark \u{200f} bom \u{feff}", "a\tb\u{1b}[31m"],
        });
        print(&capture.term().out(), &value).expect("print");
        let printed = capture.out();
        assert!(printed.ends_with("}\n"), "{printed}");
        for escape in [
            "\\u2028", "\\u202e", "\\u007f", "\\n", "\\u0085", "\\u2068", "\\u200f",
        ] {
            assert!(printed.contains(escape), "{escape} in {printed}");
        }
        assert!(
            !printed.chars().any(needs_escape),
            "nothing a terminal acts on: {printed:?}"
        );
        let parsed: serde_json::Value = serde_json::from_str(&printed).expect("JSON");
        assert_eq!(parsed, value, "the same document, spelled otherwise");
    }

    #[test]
    fn a_document_keeps_its_layout_and_ends_in_one_line_break() {
        let capture = Capture::plain();
        let document =
            "{\r\n\t\"name\": \"caf\u{e9} \u{1f600}\",\r\t\"note\": \"\u{2066}x\u{2069}\"\n}\n\n";
        print_document(&capture.term().out(), document).expect("print");
        assert_eq!(
            capture.out(),
            "{\n\t\"name\": \"caf\u{e9} \u{1f600}\",\n\t\"note\": \"\\u2066x\\u2069\"\n}\n"
        );
        let parsed: serde_json::Value = serde_json::from_str(&capture.out()).expect("JSON");
        assert_eq!(
            parsed,
            serde_json::from_str::<serde_json::Value>(document).expect("JSON")
        );
    }

    #[test]
    fn whatever_the_printer_would_respell_is_escaped_here_first() {
        for c in (0..=0x3000).filter_map(char::from_u32) {
            let respelled = matches!(ansi::visible(c.encode_utf8(&mut [0; 4])), Cow::Owned(_));
            if respelled && !matches!(c, '\n' | '\t') {
                assert!(needs_escape(c), "U+{:04X}", u32::from(c));
            }
        }
    }

    #[test]
    fn text_without_such_characters_is_not_copied() {
        assert!(matches!(escaped("{\n\t\"a\": \"b\"\n}"), Cow::Borrowed(_)));
    }
}
