//! A tool call as one line: what was called, on what, and what came of it.
//!
//! ```text
//! ⏵ read_file  src/main.rs · 120 lines
//! ✗ run_command  cargo test · exit 101 · 12s
//! ✗ run_command  make all · timed out after 120s (`command_timeout`)
//! ```
//!
//! The summaries are read from the text the tool layer writes for the
//! model. A result this module cannot read gets no summary; it never gets
//! a guessed one.

use std::collections::VecDeque;

use gpterminal_agent::toolbox::{ToolOutcome, ToolStatus};
use gpterminal_tui::calls;
use gpterminal_ui::components::Look;
use gpterminal_ui::layout;
use gpterminal_ui::style::Role;
use ratatui::text::{Line, Span};

/// The lines of a failed command's output kept under its line.
const TAIL_LINES: usize = 5;
/// The most that is kept of one line of output. A longer one loses its end.
const TAIL_LINE_CHARS: usize = 400;
/// The columns a call's subject may take in the spinner while output is
/// shown beside it.
const LIVE_SUBJECT_WIDTH: usize = 40;

/// Where the reading of a command's output stands with respect to escape
/// sequences, which may be cut anywhere between two pieces.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Escape {
    #[default]
    None,
    /// After the escape character.
    Started,
    /// In a control sequence, which ends with a letter or a sign from `@`
    /// to `~`.
    Control,
    /// In an operating system command, which ends with a bell or with an
    /// escape and a backslash.
    System,
    /// After an escape inside an operating system command.
    SystemEnding,
}

/// The end of what a running tool printed, as plain lines: without the
/// colours and cursor movements a program sends to a terminal, and with a
/// line that was rewritten in place as its last version.
#[derive(Debug, Default)]
pub(super) struct Tail {
    lines: VecDeque<String>,
    line: String,
    escape: Escape,
    /// The line was returned to its start; the next character begins it
    /// afresh. Until one comes, what stands there stays.
    returned: bool,
}

impl Tail {
    pub(super) fn push(&mut self, chunk: &str) {
        for c in chunk.chars() {
            self.escape = match (self.escape, c) {
                (Escape::None, '\x1b') => Escape::Started,
                (Escape::None, _) => {
                    self.take(c);
                    Escape::None
                }
                (Escape::Started, '[') => Escape::Control,
                (Escape::Started, ']') => Escape::System,
                (Escape::Started, _) => Escape::None,
                (Escape::Control, '@'..='~') => Escape::None,
                (Escape::Control, _) => Escape::Control,
                (Escape::System, '\x07') => Escape::None,
                (Escape::System, '\x1b') => Escape::SystemEnding,
                (Escape::SystemEnding, '\\') => Escape::None,
                (Escape::System | Escape::SystemEnding, _) => Escape::System,
            };
        }
    }

    fn take(&mut self, c: char) {
        match c {
            '\n' => {
                self.returned = false;
                let line = std::mem::take(&mut self.line);
                if !line.trim().is_empty() {
                    if self.lines.len() == TAIL_LINES {
                        self.lines.pop_front();
                    }
                    self.lines.push_back(line);
                }
            }
            '\r' => self.returned = true,
            c => {
                if std::mem::take(&mut self.returned) {
                    self.line.clear();
                }
                if self.line.chars().count() < TAIL_LINE_CHARS {
                    self.line.push(c);
                }
            }
        }
    }

    /// The line being written, or the last one written.
    fn latest(&self) -> Option<&str> {
        let unfinished = Some(self.line.as_str()).filter(|line| !line.trim().is_empty());
        unfinished.or(self.lines.back().map(String::as_str))
    }

    fn rows(&self) -> impl Iterator<Item = &str> {
        let unfinished = Some(self.line.as_str()).filter(|line| !line.trim().is_empty());
        let skipped = usize::from(unfinished.is_some() && self.lines.len() == TAIL_LINES);
        self.lines
            .iter()
            .skip(skipped)
            .map(String::as_str)
            .chain(unfinished)
    }
}

/// A tool call from its start to its end.
#[derive(Debug)]
pub(super) struct Call {
    pub id: String,
    name: String,
    subject: String,
    output: Tail,
}

impl Call {
    /// `arguments` is the JSON text as the model wrote it, which may not be
    /// JSON at all.
    pub(super) fn started(id: &str, name: &str, arguments: &str) -> Call {
        Call {
            id: id.to_owned(),
            name: name.to_owned(),
            subject: calls::subject(name, arguments),
            output: Tail::default(),
        }
    }

    pub(super) fn output(&mut self, chunk: &str) {
        self.output.push(chunk);
    }

    /// The subject on one line: a script shows its first line and that
    /// there is more.
    fn subject_line(&self, look: &Look) -> String {
        let mut lines = self.subject.lines();
        let first = lines.next().unwrap_or_default();
        if lines.next().is_some() {
            format!("{first} {}", look.glyphs.ellipsis)
        } else {
            first.to_owned()
        }
    }

    /// What the spinner says while the call runs: the call, and beside it
    /// the line its command is printing now.
    pub(super) fn running(&self, look: &Look) -> String {
        let subject = self.subject_line(look);
        let mut label = self.name.clone();
        match self.output.latest() {
            None if subject.is_empty() => {}
            None => label.push_str(&format!("  {subject}")),
            Some(latest) => {
                if !subject.is_empty() {
                    let short = layout::truncate(
                        &Line::from(subject),
                        LIVE_SUBJECT_WIDTH,
                        look.glyphs.ellipsis,
                    );
                    label.push_str(&format!("  {short}"));
                }
                label.push_str(&format!(" {} {}", look.glyphs.info, latest.trim()));
            }
        }
        label
    }

    /// The line that stays once the call has ended, and under the line of a
    /// command that failed the end of what it printed.
    pub(super) fn finished(&self, outcome: &ToolOutcome, look: &Look) -> Vec<Line<'static>> {
        let dim = look.style(Role::Dim);
        let failed_command = outcome.exit_code.is_some_and(|code| code != 0);
        let glyph = match outcome.status {
            ToolStatus::Ok if failed_command => {
                Span::styled(look.glyphs.failure, look.style(Role::Danger))
            }
            ToolStatus::Ok => Span::styled(look.glyphs.tool, dim),
            ToolStatus::Error => Span::styled(look.glyphs.failure, look.style(Role::Danger)),
            ToolStatus::Denied | ToolStatus::Cancelled => {
                Span::styled(look.glyphs.caution, look.style(Role::Caution))
            }
        };
        let separator = format!(" {} ", look.glyphs.info);
        let mut result = calls::summary(&self.name, outcome, &separator, look.glyphs);
        if let Some(result) = &mut result {
            // A long reason may take half the line, the subject the rest.
            let most = look.width() / 2;
            if layout::width(result) > most {
                *result = layout::truncate(
                    &Line::from(std::mem::take(result)),
                    most,
                    look.glyphs.ellipsis,
                )
                .to_string();
            }
        }
        let taken = layout::width(glyph.content.as_ref())
            + 1
            + layout::width(&self.name)
            + 2
            + result.as_deref().map_or(0, |result| {
                layout::width(&separator) + layout::width(result)
            });
        let subject = layout::truncate(
            &Line::from(self.subject_line(look)),
            look.width().saturating_sub(taken),
            look.glyphs.ellipsis,
        );

        let mut line = Line::from(vec![
            glyph,
            Span::raw(" "),
            Span::styled(self.name.clone(), dim),
        ]);
        if subject.width() > 0 {
            line.spans.push(Span::raw("  "));
            line.spans.push(Span::styled(subject.to_string(), dim));
        }
        if let Some(result) = result {
            line.spans.push(Span::styled(separator, dim));
            line.spans.push(Span::styled(result, dim));
        }
        // On a terminal too narrow for the name and the result alone, the
        // subject having gone already, the line loses its end.
        let mut lines = vec![layout::truncate(&line, look.width(), look.glyphs.ellipsis)];
        if failed_command || outcome.status == ToolStatus::Error {
            let rule = format!("  {} ", look.glyphs.vertical_rule);
            let room = look.width().saturating_sub(layout::width(&rule));
            for row in self.output.rows() {
                let row = layout::truncate(&Line::from(row.trim_end()), room, look.glyphs.ellipsis);
                lines.push(Line::from(vec![
                    Span::styled(rule.clone(), dim),
                    Span::styled(row.to_string(), dim),
                ]));
            }
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpterminal_core::settings::ThemeMode;
    use gpterminal_ui::style::{ColorLevel, Glyphs, Theme};

    use super::*;

    fn look(width: usize) -> Look {
        Look::sized(
            Theme::new(ThemeMode::Auto, ColorLevel::None),
            Glyphs::for_unicode(true),
            width,
        )
    }

    fn outcome(status: ToolStatus, text: &str) -> ToolOutcome {
        ToolOutcome {
            status,
            text: text.to_owned(),
            duration: Duration::from_millis(20),
            exit_code: None,
        }
    }

    fn shown(call: &Call, outcome: &ToolOutcome, width: usize) -> Vec<String> {
        call.finished(outcome, &look(width))
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn a_result_is_summed_up_from_what_the_tool_wrote() {
        for (name, text, summary) in [
            (
                "read_file",
                "File: /w/a (b).rs (lines 1-120 of 120)\n\nfn main() {}",
                Some("120 lines"),
            ),
            (
                "read_file",
                "File: /w/a.rs (lines 40-80 of 120)\n\n...",
                Some("lines 40-80 of 120"),
            ),
            (
                "read_file",
                "File: /w/one.txt (lines 1-1 of 1)\n\nx",
                Some("1 line"),
            ),
            ("read_file", "File: /w/empty (empty file)", Some("empty")),
            ("read_file", "something else entirely", None),
            (
                "list_directory",
                "Directory: /w\n- [dir] src\n- [file] Cargo.toml",
                Some("2 entries"),
            ),
            (
                "list_directory",
                "Directory: /w\n- [file] a\n... and 12 more entries",
                Some("13 entries"),
            ),
            ("list_directory", "Directory: /w", Some("0 entries")),
            ("search_text", "No matches found.", Some("no matches")),
            ("search_text", "a.rs:1:x", Some("1 match")),
            (
                "search_text",
                "a.rs:1:x\nb.rs:2:x\n...[truncated: more matches exist; narrow the pattern or the path]",
                Some("2+ matches"),
            ),
            ("glob", "No files matched.", Some("no files")),
            ("glob", "a.rs\nb.rs\nc.rs", Some("3 files")),
            (
                "glob",
                "a.rs\n... and more (showing the first 1; narrow the pattern to see the rest)",
                Some("1+ files"),
            ),
            ("write_file", "No changes required.", Some("no changes")),
            (
                "edit_file",
                "Edited file: /w/a.txt (1 edit(s) applied)\nDiff:\n--- a/a.txt\n+++ b/a.txt\n@@ -1,2 +1,3 @@\n one\n-two\n+2\n+three\n",
                Some("+2 \u{2212}1"),
            ),
            (
                "write_file",
                "Wrote file: /w/a.txt\nDiff:\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-one\n...[truncated]",
                None,
            ),
            ("web_search", "1. A result", None),
            ("create_issue", "created #12", None),
        ] {
            let outcome = outcome(ToolStatus::Ok, text);
            assert_eq!(
                calls::summary(name, &outcome, " · ", Glyphs::for_unicode(true)).as_deref(),
                summary,
                "{name}: {text}"
            );
        }
        let ascii = outcome(
            ToolStatus::Ok,
            "Wrote file: /w/a\nDiff:\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-one\n+1\n",
        );
        assert_eq!(
            calls::summary("write_file", &ascii, " - ", Glyphs::for_unicode(false)).as_deref(),
            Some("+1 -1")
        );
        let slow = ToolOutcome {
            exit_code: Some(0),
            duration: Duration::from_secs(3),
            ..outcome(ToolStatus::Ok, "")
        };
        assert_eq!(
            calls::summary("run_command", &slow, " - ", Glyphs::for_unicode(false)).as_deref(),
            Some("exit 0 - 3.0s")
        );
    }

    #[test]
    fn a_call_that_did_not_go_through_says_so_and_why() {
        let call = Call::started("1", "read_file", r#"{"path":"nope.txt"}"#);
        assert_eq!(
            shown(
                &call,
                &outcome(
                    ToolStatus::Error,
                    "Error: read file: No such file or directory (os error 2)"
                ),
                100
            ),
            ["✗ read_file  nope.txt · read file: No such file or directory (os error 2)"]
        );
        let call = Call::started("2", "run_command", r#"{"command":"rm -rf build"}"#);
        assert_eq!(
            shown(
                &call,
                &outcome(ToolStatus::Denied, "Command rejected by user."),
                100
            ),
            ["! run_command  rm -rf build · Command rejected by user"]
        );
        assert_eq!(
            shown(
                &call,
                &outcome(
                    ToolStatus::Denied,
                    "Command not run: plan mode is read-only. Describe it in your plan; it will \
                     run after the plan is approved."
                ),
                100
            ),
            ["! run_command  rm -rf build · Command not run: plan mode is read-only"]
        );
        assert_eq!(
            shown(
                &call,
                &outcome(ToolStatus::Cancelled, "Error: cancelled."),
                100
            ),
            ["! run_command  rm -rf build · cancelled"]
        );
        assert_eq!(
            shown(&call, &outcome(ToolStatus::Error, "Error: "), 100),
            ["✗ run_command  rm -rf build · failed"]
        );
    }

    #[test]
    fn a_command_shows_its_exit_status_its_time_and_on_failure_its_last_lines() {
        let mut call = Call::started("1", "run_command", r#"{"command":"cargo test"}"#);
        for chunk in ["one\ntwo\nthr", "ee\nfour\nfive\nsix\n", "seven"] {
            call.output(chunk);
        }
        let passed = ToolOutcome {
            exit_code: Some(0),
            duration: Duration::from_millis(12_300),
            ..outcome(
                ToolStatus::Ok,
                "Command: cargo test\nExit code: 0\nOutput:\n...",
            )
        };
        assert_eq!(
            shown(&call, &passed, 100),
            ["⏵ run_command  cargo test · exit 0 · 12s"]
        );
        let failed = ToolOutcome {
            exit_code: Some(101),
            ..outcome(
                ToolStatus::Ok,
                "Command: cargo test\nExit code: 101\nOutput:\n...",
            )
        };
        assert_eq!(
            shown(&call, &failed, 100),
            [
                "✗ run_command  cargo test · exit 101",
                "  │ three",
                "  │ four",
                "  │ five",
                "  │ six",
                "  │ seven"
            ]
        );
    }

    #[test]
    fn a_command_stopped_at_the_time_limit_says_so_and_not_a_status_of_its_own() {
        let mut call = Call::started("1", "run_command", r#"{"command":"make all"}"#);
        call.output("compiling\n");
        let stopped = |limit: u64| ToolOutcome {
            exit_code: Some(124),
            duration: Duration::from_secs(limit),
            ..outcome(
                ToolStatus::Ok,
                &format!(
                    "Command: make all\nExit code: 124\nOutput:\ncompiling\n[stopped: the command \
                     ran longer than {limit} seconds]"
                ),
            )
        };
        assert_eq!(
            shown(&call, &stopped(120), 100),
            [
                "✗ run_command  make all · timed out after 120s (`command_timeout`)",
                "  │ compiling"
            ]
        );
        // A command that printed such a line itself and succeeded, and one
        // that exits with the status of a timeout without having been
        // stopped, keep their own.
        let printed = ToolOutcome {
            exit_code: Some(0),
            ..outcome(
                ToolStatus::Ok,
                "Command: cat log\nExit code: 0\nOutput:\n[stopped: the command ran longer than \
                 5 seconds]",
            )
        };
        assert_eq!(
            calls::summary("run_command", &printed, " · ", Glyphs::for_unicode(true)).as_deref(),
            Some("exit 0")
        );
        let own_status = ToolOutcome {
            exit_code: Some(124),
            ..outcome(
                ToolStatus::Ok,
                "Command: exit 124\nExit code: 124\nOutput:\n(no output)",
            )
        };
        assert_eq!(
            calls::summary("run_command", &own_status, " · ", Glyphs::for_unicode(true)).as_deref(),
            Some("exit 124")
        );
    }

    #[test]
    fn a_long_subject_gives_way_to_the_result() {
        let command = format!(r#"{{"command":"echo {}"}}"#, "x".repeat(200));
        let call = Call::started("1", "run_command", &command);
        let done = ToolOutcome {
            exit_code: Some(0),
            ..outcome(ToolStatus::Ok, "")
        };
        let line = shown(&call, &done, 40).remove(0);
        assert_eq!(layout::width(&line), 40);
        assert!(line.starts_with("⏵ run_command  echo xxx"), "{line}");
        assert!(line.ends_with("… · exit 0"), "{line}");

        let script = Call::started(
            "2",
            "run_command",
            r#"{"command":"cd build\nmake\nmake install"}"#,
        );
        assert_eq!(
            shown(&script, &done, 80),
            ["⏵ run_command  cd build … · exit 0"]
        );

        // The narrowest terminal has no room for the name and the result
        // of some calls, let alone a subject.
        let code = Call::started("3", "execute_code", r#"{"language":"bash"}"#);
        assert_eq!(shown(&code, &done, 20), ["⏵ execute_code · ex…"]);
    }

    #[test]
    fn the_spinner_names_the_call_and_the_line_being_printed() {
        let look = look(80);
        let mut call = Call::started("1", "run_command", r#"{"command":"cargo build"}"#);
        assert_eq!(call.running(&look), "run_command  cargo build");
        call.output("   Compiling serde v1.0.219\n");
        assert_eq!(
            call.running(&look),
            "run_command  cargo build · Compiling serde v1.0.219"
        );
        call.output("   Compiling regex");
        assert_eq!(
            call.running(&look),
            "run_command  cargo build · Compiling regex"
        );
        let bare = Call::started("2", "list_issues", "{}");
        assert_eq!(bare.running(&look), "list_issues");
    }

    #[test]
    fn output_is_read_as_a_terminal_would_show_it() {
        let mut tail = Tail::default();
        // Colours, a title set through an operating system command, a
        // progress line rewritten in place, and a sequence cut in two.
        tail.push("\x1b[1;32m   Compiling\x1b[0m serde\n");
        tail.push("\x1b]0;building\x07");
        tail.push("\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\\n");
        tail.push(" 10%\r 55%\r100%");
        assert_eq!(tail.latest(), Some("100%"));
        tail.push("\r\n\x1b[3");
        tail.push("1mdone\x1b[0m");
        assert_eq!(
            tail.rows().collect::<Vec<_>>(),
            ["   Compiling serde", "link", "100%", "done"]
        );
        assert_eq!(tail.latest(), Some("done"));
    }

    #[test]
    fn a_tail_keeps_the_last_lines_and_bounds_each_of_them() {
        let mut tail = Tail::default();
        for number in 1..=20 {
            tail.push(&format!("line {number}\n\n"));
        }
        assert_eq!(
            tail.rows().collect::<Vec<_>>(),
            ["line 16", "line 17", "line 18", "line 19", "line 20"]
        );
        tail.push(&"x".repeat(TAIL_LINE_CHARS * 3));
        let rows: Vec<&str> = tail.rows().collect();
        assert_eq!(rows.len(), TAIL_LINES);
        assert_eq!(rows[0], "line 17");
        assert_eq!(rows[4].chars().count(), TAIL_LINE_CHARS);
    }
}
