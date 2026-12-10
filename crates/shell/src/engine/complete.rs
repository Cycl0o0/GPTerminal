//! Completion: the engine's bash-compatible completion (programmable
//! completion, commands, files, variables), made ready for a line editor.
//!
//! The engine returns raw candidates and treats only the first word of the
//! whole line as a command name. Two things are added here: the line is
//! completed from the start of the simple command under the cursor, so that
//! `echo x | git che` reaches git's completion; and file names are marked,
//! quoted and cut down to their last component.

use std::collections::HashSet;
use std::path::Path;

use brush_core::escape::{QuoteMode, QuoteOptions, quote};
use brush_core::sys::fs::{ends_with_path_separator, rfind_path_separator};

use super::Engine;
use super::lex::{Lexeme, MAX_NESTING, Outline, is_assignment, opens_command, tokenize};

/// One way to complete the word under the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Candidate {
    /// What to insert, quoted as the line needs it.
    pub text: String,
    /// The bytes of the line it replaces.
    pub start: usize,
    pub end: usize,
    pub directory: bool,
    /// The word is finished: a space belongs after it.
    pub append_space: bool,
}

impl Engine {
    /// Candidates for the word that ends at byte `pos` of `line`.
    pub(crate) async fn complete(&mut self, line: &str, pos: usize) -> Vec<Candidate> {
        // The engine parses the line to complete it, one call deep per
        // level of nesting.
        let too_deep =
            tokenize(line).is_some_and(|tokens| Outline::of(&tokens).deepest() > MAX_NESTING);
        if too_deep {
            return Vec::new();
        }
        let offset = command_start(line, pos);
        let (line, pos) = (&line[offset..], pos - offset);
        let Ok(completions) = self.shell.complete(line, pos).await else {
            return Vec::new();
        };

        let quote_mode = match open_quote(line, pos) {
            Some('\'') => QuoteMode::SingleQuote,
            Some(_) => QuoteMode::DoubleQuote,
            None => QuoteMode::BackslashEscape,
        };
        let shape = Shape {
            line,
            start: completions.insertion_index,
            end: completions.insertion_index + completions.delete_count,
            at_line_end: pos == line.len(),
            filenames: completions.options.treat_as_filenames,
            autoquote: !completions.options.no_autoquote_filenames,
            trailing_space: !completions.options.no_trailing_space_at_end_of_line,
            quote_mode,
        };

        let working_dir = self.shell.working_dir().to_path_buf();
        let mut seen = HashSet::new();
        completions
            .candidates
            .into_iter()
            .filter(|candidate| seen.insert(candidate.clone()))
            .map(|candidate| {
                let mut shaped = shape.apply(candidate, &working_dir);
                shaped.start += offset;
                shaped.end += offset;
                shaped
            })
            .collect()
    }
}

struct Shape<'a> {
    line: &'a str,
    start: usize,
    end: usize,
    at_line_end: bool,
    filenames: bool,
    autoquote: bool,
    trailing_space: bool,
    quote_mode: QuoteMode,
}

impl Shape<'_> {
    fn apply(&self, mut text: String, working_dir: &Path) -> Candidate {
        let (mut start, mut end) = (self.start, self.end);
        let mut directory = false;
        if self.filenames {
            if !ends_with_path_separator(&text) && working_dir.join(&text).is_dir() {
                text.push('/');
            }
            directory = ends_with_path_separator(&text);
            if self.autoquote {
                let options = QuoteOptions::builder()
                    .preferred_mode(self.quote_mode)
                    .leave_tilde(true)
                    .build();
                text = quote(&text, &options).into_owned();
            }
            // Only the last path component is offered, so a menu shows
            // `file`, not `dir/sub/file`.
            if let Some(replaced) = self.line.get(start..end)
                && let Some(separator) = rfind_path_separator(replaced)
                && text.starts_with(&replaced[..=separator])
            {
                text = text.split_off(separator + 1);
                start += separator + 1;
            }
            end = end.max(start);
        }
        Candidate {
            text,
            start,
            end,
            directory,
            append_space: self.at_line_end && self.trailing_space && !directory,
        }
    }
}

/// The quote character still open at byte `pos`, which decides how a file
/// name is quoted.
fn open_quote(line: &str, pos: usize) -> Option<char> {
    let mut quote = None;
    let mut escaped = false;
    for (index, c) in line.char_indices() {
        if index >= pos {
            break;
        }
        if escaped {
            escaped = false;
        } else if let Some(open) = quote {
            if c == open {
                quote = None;
            } else if c == '\\' && open == '"' {
                escaped = true;
            }
        } else if c == '\\' {
            escaped = true;
        } else if c == '\'' || c == '"' {
            quote = Some(c);
        }
    }
    quote
}

/// Byte offset at which the simple command under the cursor starts: after
/// the last control operator, reserved word or assignment before `pos`.
pub(crate) fn command_start(line: &str, pos: usize) -> usize {
    let Some(before) = line.get(..pos) else {
        return 0;
    };
    // An unfinished quote or substitution: complete the line as it is.
    let Some(tokens) = tokenize(before) else {
        return 0;
    };

    let mut start = 0;
    let mut at_command = true;
    for token in &tokens {
        if token.separates_commands() {
            start = token.end;
            at_command = true;
        } else if token.kind == Lexeme::Word {
            // The word that ends at the cursor is the one being completed.
            if token.end >= before.len() && !before.ends_with(char::is_whitespace) {
                break;
            }
            if at_command {
                if opens_command(&token.text) || is_assignment(&token.text) {
                    start = token.end;
                } else {
                    at_command = false;
                }
            }
        }
    }
    let rest = &before[start..];
    start + (rest.len() - rest.trim_start().len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_under_the_cursor_starts_after_operators_and_prefixes() {
        for (line, expected) in [
            ("git che", "git che"),
            ("echo x | git che", "git che"),
            ("true && gre", "gre"),
            ("(gre", "gre"),
            ("if gre", "gre"),
            ("FOO=bar gre", "gre"),
            ("echo a; FOO=1 BAR=2 make t", "make t"),
            ("while true; do ech", "ech"),
            ("cat file ", "cat file "),
            ("echo 'a | b' c", "echo 'a | b' c"),
        ] {
            let start = command_start(line, line.len());
            assert_eq!(&line[start..], expected, "{line}");
        }
    }

    #[test]
    fn an_unfinished_quote_is_completed_from_the_start_of_the_line() {
        assert_eq!(command_start("echo x | cat 'my fi", 19), 0);
    }

    #[test]
    fn only_the_text_before_the_cursor_decides() {
        let line = "git che | wc";
        let start = command_start(line, 7);
        assert_eq!(start, 0);
    }

    #[test]
    fn the_open_quote_is_found() {
        assert_eq!(open_quote("cat 'my fi", 10), Some('\''));
        assert_eq!(open_quote("cat \"my fi", 10), Some('"'));
        assert_eq!(open_quote("cat 'a' fi", 10), None);
        assert_eq!(open_quote("cat \\'a fi", 10), None);
        assert_eq!(open_quote("cat \"a\\\" fi", 11), Some('"'));
    }

    fn shape(line: &str, start: usize) -> Shape<'_> {
        Shape {
            line,
            start,
            end: line.len(),
            at_line_end: true,
            filenames: true,
            autoquote: true,
            trailing_space: true,
            quote_mode: QuoteMode::BackslashEscape,
        }
    }

    // File names are quoted and separated the Unix way in these two.
    #[cfg(unix)]
    #[test]
    fn a_file_candidate_is_cut_to_its_last_component_and_quoted() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir_all(dir.path().join("sub/inner dir")).expect("create");
        std::fs::write(dir.path().join("sub/my file.txt"), "").expect("write");

        let line = "cat sub/m";
        let file = shape(line, 4).apply(String::from("sub/my file.txt"), dir.path());
        assert_eq!(file.text, "my\\ file.txt");
        assert_eq!((file.start, file.end), (8, 9));
        assert!(!file.directory);
        assert!(file.append_space);

        let line = "cat sub/i";
        let directory = shape(line, 4).apply(String::from("sub/inner dir"), dir.path());
        assert_eq!(directory.text, "inner\\ dir/");
        assert!(directory.directory);
        assert!(!directory.append_space, "a directory invites its contents");
    }

    #[cfg(unix)]
    #[test]
    fn a_candidate_inside_quotes_is_quoted_the_same_way() {
        let dir = tempfile::tempdir().expect("temp dir");
        let line = "cat 'my f";
        let mut shape = shape(line, 4);
        shape.quote_mode = QuoteMode::SingleQuote;
        let candidate = shape.apply(String::from("my file"), dir.path());
        assert_eq!(candidate.text, "'my file'");
        assert_eq!((candidate.start, candidate.end), (4, 9));
    }

    #[test]
    fn words_that_are_not_file_names_are_left_alone() {
        let dir = tempfile::tempdir().expect("temp dir");
        let line = "git che";
        let mut shape = shape(line, 4);
        shape.filenames = false;
        let candidate = shape.apply(String::from("checkout"), dir.path());
        assert_eq!(candidate.text, "checkout");
        assert_eq!((candidate.start, candidate.end), (4, 7));
        assert!(candidate.append_space);
    }
}
