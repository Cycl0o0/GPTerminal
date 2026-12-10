//! A tool call in the words of its one line, for the full-screen
//! conversation and the inline REPL alike: what it is about, and what came
//! of it as the tool's own output says.

use std::time::Duration;

use gpterminal_agent::toolbox::{ToolOutcome, ToolStatus};
use gpterminal_ui::diff;
use gpterminal_ui::style::Glyphs;
use gpterminal_ui::units::{self, counted};
use serde_json::Value;

/// What a call is about: the one argument a reader looks for.
pub fn subject(name: &str, arguments: &str) -> String {
    let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(arguments) else {
        return arguments.trim().to_owned();
    };
    let text = |key: &str| {
        fields
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    let within = |what: &str| match (text(what), text("path")) {
        (Some(what), Some(path)) => format!("{what} in {path}"),
        (Some(what), None) => what.to_owned(),
        (None, _) => String::new(),
    };
    let named = |key: &str| text(key).unwrap_or_default().to_owned();
    match name {
        "read_file" | "write_file" | "edit_file" => named("path"),
        "list_directory" => text("path").unwrap_or(".").to_owned(),
        "search_text" | "glob" => within("pattern"),
        "web_search" => named("query"),
        "fetch_url" => named("url"),
        "save_memory" | "delete_memory" => named("key"),
        "run_command" => named("command"),
        "execute_code" => named("language"),
        // A tool of an MCP server or of a remote agent: nothing is known
        // about its arguments but that they are these.
        _ if fields.is_empty() => String::new(),
        _ => Value::Object(fields).to_string(),
    }
}

/// What came of a call, in a few words, and how long it took when that was
/// long enough to notice, with `separator` between the two.
pub fn summary(
    name: &str,
    outcome: &ToolOutcome,
    separator: &str,
    glyphs: &Glyphs,
) -> Option<String> {
    // Not the exit status the tool layer gives such a command, which reads
    // as the command's own, and not the time it took, which is the limit:
    // that is given as the setting holds it, in seconds.
    if let Some(limit) = time_limit(outcome) {
        return Some(format!("timed out after {limit}s (`command_timeout`)"));
    }
    let said = match (outcome.status, outcome.exit_code) {
        (ToolStatus::Cancelled, _) => Some("cancelled".to_owned()),
        (ToolStatus::Ok, Some(code)) => Some(format!("exit {code}")),
        (ToolStatus::Ok, None) => result(name, &outcome.text, glyphs),
        (ToolStatus::Error | ToolStatus::Denied, _) => Some(reason(&outcome.text)),
    };
    let took =
        (outcome.duration >= Duration::from_secs(1)).then(|| units::duration(outcome.duration));
    match (said, took) {
        (Some(said), Some(took)) => Some(format!("{said}{separator}{took}")),
        (said, took) => said.or(took),
    }
}

/// The seconds of the time limit a command was stopped at, read from the
/// line the tool layer ends the output of such a command with:
/// `[stopped: the command ran longer than 120 seconds]`. A command that
/// succeeded was not stopped, whatever its own output ends with.
fn time_limit(outcome: &ToolOutcome) -> Option<u64> {
    if outcome.exit_code.is_none_or(|code| code == 0) {
        return None;
    }
    outcome
        .text
        .lines()
        .next_back()?
        .strip_prefix("[stopped: the command ran longer than ")?
        .strip_suffix(" seconds]")?
        .parse()
        .ok()
}

/// Why a call failed or was refused: the first sentence of what the model
/// was told, without the `Error: ` every failure starts with.
fn reason(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default();
    let line = line.strip_prefix("Error: ").unwrap_or(line);
    let sentence = line.split_once(". ").map_or(line, |(first, _)| first);
    let sentence = sentence.trim().trim_end_matches('.');
    if sentence.is_empty() {
        "failed".to_owned()
    } else {
        sentence.to_owned()
    }
}

/// The size of a successful result, for the tools whose result has one.
fn result(name: &str, text: &str, glyphs: &Glyphs) -> Option<String> {
    match name {
        "read_file" => lines_read(text),
        "list_directory" => {
            let listed = text.lines().filter(|line| line.starts_with("- [")).count();
            let more = text
                .lines()
                .last()
                .and_then(|line| line.strip_prefix("... and ")?.strip_suffix(" more entries"))
                .and_then(|more| more.parse::<usize>().ok())
                .unwrap_or(0);
            Some(counted(listed + more, "entry", "entries"))
        }
        "search_text" => found(
            text,
            "No matches found.",
            "...[truncated",
            "match",
            "matches",
        ),
        "glob" => found(text, "No files matched.", "... and more", "file", "files"),
        "write_file" | "edit_file" => change(text, glyphs),
        _ => None,
    }
}

/// `File: <path> (lines 1-120 of 120)` or `File: <path> (empty file)`.
fn lines_read(text: &str) -> Option<String> {
    let heading = text.lines().next()?.strip_suffix(')')?;
    let (_, span) = heading.rsplit_once(" (")?;
    if span == "empty file" {
        return Some("empty".to_owned());
    }
    let (range, total) = span.strip_prefix("lines ")?.split_once(" of ")?;
    let (first, last) = range.split_once('-')?;
    if first == "1" && last == total {
        Some(counted(total.parse().ok()?, "line", "lines"))
    } else {
        Some(format!("lines {range} of {total}"))
    }
}

/// One found thing per line, up to a line that says there were more.
fn found(text: &str, nothing: &str, more: &str, one: &str, many: &str) -> Option<String> {
    if text == nothing {
        return Some(format!("no {many}"));
    }
    let listed = text.lines().filter(|line| !line.starts_with(more)).count();
    let cut = text.lines().any(|line| line.starts_with(more));
    Some(if cut {
        format!("{listed}+ {many}")
    } else {
        counted(listed, one, many)
    })
}

/// The lines a write added and removed, counted in the diff the model was
/// given. A diff too long to be given whole is not counted.
fn change(text: &str, glyphs: &Glyphs) -> Option<String> {
    if text == "No changes required." {
        return Some("no changes".to_owned());
    }
    let (_, patch) = text.split_once("\nDiff:\n")?;
    if patch.ends_with("...[truncated]") {
        return None;
    }
    let (added, removed) = diff::parse(patch)
        .iter()
        .map(|file| file.stat())
        .fold((0, 0), |sum, stat| (sum.0 + stat.0, sum.1 + stat.1));
    let minus = glyphs.minus;
    match (added, removed) {
        (0, 0) => None,
        (added, 0) => Some(format!("+{added}")),
        (0, removed) => Some(format!("{minus}{removed}")),
        (added, removed) => Some(format!("+{added} {minus}{removed}")),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_subject_is_the_argument_a_reader_looks_for() {
        for (name, arguments, subject) in [
            (
                "read_file",
                r#"{"path":"src/main.rs","offset":40}"#,
                "src/main.rs",
            ),
            ("list_directory", "{}", "."),
            ("list_directory", r#"{"path":"docs"}"#, "docs"),
            (
                "search_text",
                r#"{"pattern":"log\\.Printf"}"#,
                r"log\.Printf",
            ),
            (
                "search_text",
                r#"{"pattern":"TODO","path":"src"}"#,
                "TODO in src",
            ),
            ("glob", r#"{"pattern":"**/*.rs"}"#, "**/*.rs"),
            ("web_search", r#"{"query":"rust 1.95"}"#, "rust 1.95"),
            (
                "fetch_url",
                r#"{"url":"https://example.com/a"}"#,
                "https://example.com/a",
            ),
            (
                "save_memory",
                r#"{"key":"editor","value":"helix"}"#,
                "editor",
            ),
            ("run_command", r#"{"command":" cargo test "}"#, "cargo test"),
            (
                "execute_code",
                r#"{"language":"python","code":"print(1)"}"#,
                "python",
            ),
            ("write_file", r#"{"path":"a.txt","content":"x"}"#, "a.txt"),
            (
                "create_issue",
                r#"{"title":"Crash"}"#,
                r#"{"title":"Crash"}"#,
            ),
            ("list_issues", "{}", ""),
            // What the model wrote is shown when it is not an object.
            ("run_command", r#"{"command": "ls"#, r#"{"command": "ls"#),
        ] {
            assert_eq!(
                super::subject(name, arguments),
                subject,
                "{name} {arguments}"
            );
        }
    }
}
