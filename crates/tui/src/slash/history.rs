//! The file that keeps what was typed at the prompt, for recall:
//! `history_code` for code, `history_chat` for chat.
//!
//! The format is the one 3.x's code prompt wrote: a JSON array of strings
//! on one line, oldest first, at most [`LIMIT`] of them. Both front ends
//! read and write the same file, so a line typed in one comes back in the
//! other.

use std::io;
use std::path::Path;

use gpterminal_core::fsutil::{self, Access};

/// The most entries kept, as in 3.x; the oldest go first.
pub const LIMIT: usize = 1000;

/// What the file holds, the newest [`LIMIT`] entries of it. A file that is
/// missing, unreadable or not such an array is an empty history, as it was
/// in 3.x.
pub fn load(path: &Path) -> Vec<String> {
    let mut entries: Vec<String> = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let excess = entries.len().saturating_sub(LIMIT);
    entries.drain(..excess);
    entries
}

/// Adds `entry` to `entries`, making room past [`LIMIT`]. A blank entry
/// and a repeat of the newest one are not kept. Returns whether `entries`
/// changed, and so whether the file has to be written.
pub fn remember(entries: &mut Vec<String>, entry: &str) -> bool {
    if entry.trim().is_empty() || entries.last().is_some_and(|last| last == entry) {
        return false;
    }
    entries.push(entry.to_owned());
    let excess = entries.len().saturating_sub(LIMIT);
    entries.drain(..excess);
    true
}

/// Replaces the file with `entries`. What was typed can be anything that
/// was pasted, so the file is the user's alone.
pub fn store(path: &Path, entries: &[String]) -> io::Result<()> {
    let json = serde_json::to_vec(entries).map_err(io::Error::other)?;
    fsutil::write_atomic(path, &json, Access::Private)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_is_a_compact_json_array_as_3x_wrote_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join("history_code");

        store(&path, &["explain main.go".into(), "two\nlines".into()]).unwrap();

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            r#"["explain main.go","two\nlines"]"#
        );
        assert_eq!(load(&path), ["explain main.go", "two\nlines"]);
    }

    #[test]
    fn blanks_and_repeats_are_not_kept_and_the_oldest_make_room() {
        let mut entries = Vec::new();
        for entry in ["explain main.go", "  ", "explain main.go", "/status"] {
            remember(&mut entries, entry);
        }
        assert_eq!(entries, ["explain main.go", "/status"]);
        assert!(!remember(&mut entries, "/status"));

        let mut full: Vec<String> = (0..LIMIT).map(|n| format!("line {n}")).collect();
        assert!(remember(&mut full, "newest"));
        assert_eq!(full.len(), LIMIT);
        assert_eq!(
            (full[0].as_str(), full[LIMIT - 1].as_str()),
            ("line 1", "newest")
        );
    }

    #[test]
    fn a_longer_file_is_read_as_its_newest_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history_chat");
        let many: Vec<String> = (0..LIMIT + 5).map(|n| format!("line {n}")).collect();
        store(&path, &many).unwrap();

        let loaded = load(&path);

        assert_eq!(loaded.len(), LIMIT);
        assert_eq!(loaded[0], "line 5");
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history_chat");
        store(&path, &["hello".into()]).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn a_file_that_is_no_history_reads_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history_code");
        assert!(load(&path).is_empty());
        std::fs::write(&path, "not json").unwrap();
        assert!(load(&path).is_empty());
        std::fs::write(&path, r#"{"entries": []}"#).unwrap();
        assert!(load(&path).is_empty());
    }
}
