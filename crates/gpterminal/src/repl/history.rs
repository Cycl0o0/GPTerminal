//! The input history at the REPL's prompt: `gpterminal_tui::slash::history`'s
//! file, which the full-screen UI reads and writes too, and what the REPL
//! says when it cannot be written.

use std::io;
use std::path::{Path, PathBuf};

use gpterminal_tui::slash::history;
use gpterminal_ui::Term;
use gpterminal_ui::components::Status;

pub(super) struct InputHistory {
    path: PathBuf,
    entries: Vec<String>,
    /// The file could not be written once already, which has been said.
    failed: bool,
}

impl InputHistory {
    pub(super) fn load(path: &Path) -> InputHistory {
        InputHistory {
            path: path.to_path_buf(),
            entries: history::load(path),
            failed: false,
        }
    }

    pub(super) fn entries(&self) -> &[String] {
        &self.entries
    }

    /// Adds a line the user submitted and writes the file, as
    /// [`history::remember`] keeps it.
    pub(super) fn add(&mut self, line: &str) -> io::Result<()> {
        if !history::remember(&mut self.entries, line) {
            return Ok(());
        }
        history::store(&self.path, &self.entries)
    }

    /// [`add`](Self::add) for a prompt: a file that cannot be written is
    /// said once on `term`, and the conversation goes on without it.
    pub(super) fn remember(&mut self, line: &str, term: &Term) {
        if let Err(error) = self.add(line) {
            if !self.failed {
                let _ = term.err().show(&Status::caution(format!(
                    "what you type is not kept for recall: {error}"
                )));
            }
            self.failed = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_kept_in_the_3x_format_without_blanks_or_repeats() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("history_code");
        let mut history = InputHistory::load(&path);
        for line in [
            "explain main.go",
            "  ",
            "explain main.go",
            "two\nlines",
            "/status",
        ] {
            history.add(line).expect("write");
        }
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            r#"["explain main.go","two\nlines","/status"]"#
        );
        assert_eq!(
            InputHistory::load(&path).entries(),
            ["explain main.go", "two\nlines", "/status"]
        );
    }

    #[test]
    fn a_file_that_is_no_history_reads_as_none_and_is_replaced() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("history_code");
        std::fs::write(&path, r#"{"entries": ["x"]}"#).expect("write");
        let mut history = InputHistory::load(&path);
        assert!(history.entries().is_empty());
        history.add("first").expect("write");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            r#"["first"]"#
        );
    }

    #[test]
    fn a_file_that_cannot_be_written_is_said_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        // A directory where the file would go: it cannot be replaced.
        let path = dir.path().join("history_chat");
        std::fs::create_dir(&path).expect("mkdir");
        let capture = gpterminal_ui::Capture::plain();
        let mut history = InputHistory::load(&path);

        history.remember("one", capture.term());
        history.remember("two", capture.term());

        let said = capture.err();
        assert_eq!(said.matches("not kept for recall").count(), 1, "{said}");
        assert_eq!(history.entries(), ["one", "two"]);
    }
}
