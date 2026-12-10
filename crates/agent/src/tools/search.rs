//! `search_text`: a regular-expression search over the files of the
//! workspace, done in this process.
//!
//! 3.x ran `rg`, or `grep -R` where there was none, and passed the pattern
//! as a bare argument: a pattern that began with `-` became an option
//! (`--pre=sh` runs a program per file), `grep` followed links out of the
//! workspace, and the answer depended on which of the two was installed.

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;

use gpterminal_core::fsutil;
use gpterminal_exec::MAX_OUTPUT_CHARS;
use ignore::WalkBuilder;
use regex::bytes::{Regex, RegexBuilder};
use serde::Deserialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::{Call, Flow, Reply, Tools, blocking, parse, shown_from};

/// How much of one line is searched and kept in memory, in bytes. What a
/// longer line (a minified bundle) holds beyond that is not looked at.
const MAX_LINE_BYTES: u64 = 64 * 1024;

/// Characters of a matching line that are shown.
const MAX_SHOWN_CHARS: usize = 400;

/// Lines of one file that are read between two looks at the cancellation
/// token, so that a search can be stopped inside a very large file.
const LINES_BETWEEN_CHECKS: usize = 1024;

#[derive(Deserialize)]
struct SearchArgs {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
}

impl Tools {
    pub(super) async fn search_text(&self, arguments: Value, call: &mut Call<'_>) -> Flow {
        let args: SearchArgs = parse(arguments)?;
        if args.pattern.is_empty() {
            return Err(Reply::error("pattern cannot be empty"));
        }
        let regex = RegexBuilder::new(&args.pattern)
            .build()
            .map_err(|error| Reply::error(format!("invalid search pattern: {error}")))?;
        let root = self.resolve(args.path.as_deref().unwrap_or_default())?;
        let cwd = self.cwd();
        let cancel = call.cancel.clone();
        let found = match blocking(move || search(&root, &cwd, &regex, &cancel)).await? {
            Ok(found) => found,
            Err(Stopped::Cancelled) => return Err(Reply::cancelled()),
            Err(Stopped::Unsearchable(why)) => {
                return Err(Reply::error(format!("search text: {why}")));
            }
        };
        if found.lines.is_empty() {
            return Ok(Reply::ok("No matches found."));
        }
        let mut text = found.lines.join("\n");
        if found.truncated {
            text.push_str("\n...[truncated: more matches exist; narrow the pattern or the path]");
        }
        Ok(Reply::ok(text))
    }
}

/// A walk over `root` in a fixed order that stays inside it: links are not
/// followed and hidden files are visited. What ripgrep would skip is
/// skipped: the files a git checkout's `.gitignore` files exclude, up to
/// the root of the checkout, and those `.ignore` files exclude. The user's
/// global git excludes are not read, so a checkout gives the same answer
/// on every machine.
pub(super) fn walk(root: &Path) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .git_global(false)
        .follow_links(false)
        .sort_by_file_name(Ord::cmp);
    builder
}

/// Why a walk gave no result.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Stopped {
    Cancelled,
    /// The place to search cannot be searched. The text names it and says
    /// why.
    Unsearchable(String),
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Found {
    /// `path:line:text`, in walk order.
    lines: Vec<String>,
    /// There were more matches than a result may hold.
    truncated: bool,
}

fn search(
    root: &Path,
    cwd: &Path,
    regex: &Regex,
    cancel: &CancellationToken,
) -> Result<Found, Stopped> {
    // A mistyped path and a directory that may not be read hold no match
    // either, and the answer must not be the same as for one that was
    // searched.
    if let Err(error) = searchable(root) {
        return Err(Stopped::Unsearchable(format!(
            "{}: {error}",
            root.display()
        )));
    }
    let mut found = Found::default();
    let mut budget = MAX_OUTPUT_CHARS;
    let entries = walk(root)
        .filter_entry(|entry| entry.depth() == 0 || entry.file_name() != ".git")
        .build();
    for entry in entries {
        if cancel.is_cancelled() {
            return Err(Stopped::Cancelled);
        }
        // An entry further down that cannot be read is passed over, as a
        // file that cannot be opened is below: the search covers what it
        // can.
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let path = shown_from(cwd, entry.path());
        let Some(matches) = matches_in(entry.path(), regex, budget, cancel) else {
            return Err(Stopped::Cancelled);
        };
        for (number, text) in matches {
            let line = format!("{path}:{number}:{text}");
            let cost = line.chars().count() + 1;
            if cost > budget {
                found.truncated = true;
                return Ok(found);
            }
            budget -= cost;
            found.lines.push(line);
        }
    }
    Ok(found)
}

/// Opens the file or the directory a search starts at, to learn whether it
/// can be searched at all.
fn searchable(root: &Path) -> io::Result<()> {
    let kind = fs::metadata(root)?;
    if kind.is_dir() {
        fs::read_dir(root).map(drop)
    } else if kind.is_file() {
        File::open(root).map(drop)
    } else {
        // Opening a named pipe would wait for a writer.
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a file or a directory",
        ))
    }
}

/// The matching lines of one file with their numbers, or `None` when the
/// search was cancelled meanwhile. A file that cannot be read or holds a
/// NUL byte has none: it is not text. Collecting stops once the lines hold
/// more than `budget` characters.
fn matches_in(
    path: &Path,
    regex: &Regex,
    budget: usize,
    cancel: &CancellationToken,
) -> Option<Vec<(usize, String)>> {
    let Ok(file) = File::open(path) else {
        return Some(Vec::new());
    };
    let mut reader = BufReader::new(file);
    let mut matches = Vec::new();
    let mut collected = 0;
    let mut line = Vec::new();
    let mut number = 0;
    while collected <= budget {
        if number % LINES_BETWEEN_CHECKS == 0 && cancel.is_cancelled() {
            return None;
        }
        line.clear();
        match (&mut reader)
            .take(MAX_LINE_BYTES)
            .read_until(b'\n', &mut line)
        {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => return Some(Vec::new()),
        }
        number += 1;
        if line.contains(&0) {
            return Some(Vec::new());
        }
        if !line.ends_with(b"\n") && line.len() as u64 == MAX_LINE_BYTES {
            // The rest of an overlong line belongs to no other line.
            if reader.skip_until(b'\n').is_err() {
                return Some(Vec::new());
            }
        }
        let text = line.strip_suffix(b"\n").unwrap_or(&line);
        let text = text.strip_suffix(b"\r").unwrap_or(text);
        if regex.is_match(text) {
            let text = String::from_utf8_lossy(text);
            let kept = fsutil::head(&text, MAX_SHOWN_CHARS);
            let text = if kept.len() < text.len() {
                format!("{kept} [...]")
            } else {
                text.into_owned()
            };
            collected += text.len();
            matches.push((number, text));
        }
    }
    Some(matches)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn a_cancelled_search_stops_inside_a_file_and_is_not_an_answer() {
        let dir = tempfile::tempdir().unwrap();
        let mut file = File::create(dir.path().join("big.log")).unwrap();
        for _ in 0..3 * LINES_BETWEEN_CHECKS {
            file.write_all(b"needle\n").unwrap();
        }
        let regex = Regex::new("needle").unwrap();
        let path = dir.path().join("big.log");

        let running = CancellationToken::new();
        let all = matches_in(&path, &regex, usize::MAX, &running).unwrap();
        assert_eq!(all.len(), 3 * LINES_BETWEEN_CHECKS);

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert_eq!(matches_in(&path, &regex, usize::MAX, &cancelled), None);
        assert_eq!(
            search(dir.path(), dir.path(), &regex, &cancelled),
            Err(Stopped::Cancelled)
        );
    }

    #[test]
    fn a_place_that_cannot_be_searched_is_not_a_place_without_matches() {
        let dir = tempfile::tempdir().unwrap();
        let regex = Regex::new("x").unwrap();
        let running = CancellationToken::new();
        let missing = dir.path().join("scr");
        let Err(Stopped::Unsearchable(why)) = search(&missing, dir.path(), &regex, &running) else {
            panic!("a missing directory was searched");
        };
        assert!(
            why.starts_with(&format!("{}: ", missing.display())),
            "{why}"
        );
        assert_eq!(
            search(dir.path(), dir.path(), &regex, &running),
            Ok(Found::default())
        );
    }
}
