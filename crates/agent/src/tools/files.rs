//! `read_file` and `list_directory`.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;

use serde::{Deserialize, Deserializer};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::{Call, Flow, Reply, Tools, blocking, parse};

/// The most text one `read_file` call returns, in bytes. A larger file is
/// read in pages.
const MAX_READ_BYTES: usize = 500_000;

/// Entries one `list_directory` call names.
const MAX_LIST_ENTRIES: usize = 200;

#[derive(Deserialize)]
struct ReadArgs {
    path: String,
    #[serde(default, deserialize_with = "whole_number")]
    offset: Option<i64>,
    #[serde(default, deserialize_with = "whole_number")]
    limit: Option<i64>,
}

#[derive(Deserialize)]
struct ListArgs {
    #[serde(default)]
    path: Option<String>,
}

/// A whole number, however the model wrote it: `10`, `10.0` or `"10"`.
/// Models slip between these, and a type error helps nobody.
fn whole_number<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<i64>, D::Error> {
    use serde::de::Error;

    let value = Value::deserialize(deserializer)?;
    let number = match &value {
        Value::Null => return Ok(None),
        Value::Number(number) => number.as_i64().or_else(|| {
            number
                .as_f64()
                .filter(|float| float.fract() == 0.0 && float.abs() < 1e15)
                .map(|float| float as i64)
        }),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    };
    number
        .map(Some)
        .ok_or_else(|| D::Error::custom(format!("expected a whole number, found {value}")))
}

impl Tools {
    pub(super) async fn read_file(&self, arguments: Value, call: &mut Call<'_>) -> Flow {
        let args: ReadArgs = parse(arguments)?;
        let path = self.resolve(&args.path)?;
        let first = args.offset.map_or(1, |offset| offset.max(1)) as usize;
        let limit = args
            .limit
            .filter(|limit| *limit > 0)
            .map(|limit| limit as usize);
        let cancel = call.cancel.clone();
        let page = {
            let path = path.clone();
            blocking(move || read_page(&path, first, limit, &cancel)).await?
        };
        let page = match page {
            Ok(page) => page,
            Err(ReadFailure::Cancelled) => return Err(Reply::cancelled()),
            Err(ReadFailure::Other(message)) => return Err(Reply::error(message)),
        };
        let shown = path.display();
        if page.total == 0 {
            return Ok(Reply::ok(format!("File: {shown} (empty file)")));
        }
        if first > page.total {
            return Err(Reply::error(format!(
                "offset {first} is past the end of the file ({} lines)",
                page.total
            )));
        }
        let mut text = format!(
            "File: {shown} (lines {first}-{} of {})\n\n{}",
            page.last, page.total, page.body
        );
        if let Some(note) = page.note() {
            if !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&note);
        }
        Ok(Reply::ok(text))
    }

    pub(super) async fn list_directory(&self, arguments: Value, _call: &mut Call<'_>) -> Flow {
        let args: ListArgs = parse(arguments)?;
        let dir = self.resolve(args.path.as_deref().unwrap_or_default())?;
        let listed = {
            let dir = dir.clone();
            blocking(move || list(&dir)).await?
        };
        let entries = listed.map_err(|error| Reply::error(format!("read directory: {error}")))?;
        let mut text = format!("Directory: {}", dir.display());
        for (name, is_dir) in entries.iter().take(MAX_LIST_ENTRIES) {
            let kind = if *is_dir { "dir" } else { "file" };
            text.push_str(&format!("\n- [{kind}] {name}"));
        }
        if entries.len() > MAX_LIST_ENTRIES {
            text.push_str(&format!(
                "\n... and {} more entries",
                entries.len() - MAX_LIST_ENTRIES
            ));
        }
        Ok(Reply::ok(text))
    }
}

/// The names in `dir` in byte order, each with whether it is a directory
/// or leads to one.
fn list(dir: &Path) -> io::Result<Vec<(String, bool)>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let is_dir = match entry.file_type() {
            Ok(kind) if kind.is_symlink() => entry.path().is_dir(),
            Ok(kind) => kind.is_dir(),
            Err(_) => false,
        };
        entries.push((entry.file_name().to_string_lossy().into_owned(), is_dir));
    }
    entries.sort();
    Ok(entries)
}

/// The lines of a file that one call returns.
#[derive(Debug, PartialEq, Eq)]
struct Page {
    body: String,
    /// The number of the last line in `body`; one less than the first line
    /// asked for when there is none.
    last: usize,
    /// How many lines the file has. A final line without a newline counts;
    /// the newline that ends the last line does not start another.
    total: usize,
    /// Lines were left out because the page had reached its size.
    full: bool,
    /// The last line in `body` is not all of that line: it alone is larger
    /// than a page.
    cut_line: bool,
}

impl Page {
    /// What to say after the body when it is not the rest of the file.
    fn note(&self) -> Option<String> {
        // A page that starts past the end has no last line within the file.
        let remaining = self.total.saturating_sub(self.last);
        let next = self.last + 1;
        let more = match remaining {
            0 => None,
            1 => Some(format!("1 more line, continue with offset={next}")),
            count => Some(format!("{count} more lines, continue with offset={next}")),
        };
        if self.cut_line {
            let more = more.map(|more| format!("; {more}")).unwrap_or_default();
            Some(format!(
                "...[truncated: line {} is longer than the {MAX_READ_BYTES} bytes one read \
                 returns and was cut{more}]",
                self.last
            ))
        } else if self.full {
            more.map(|more| format!("...[truncated at {MAX_READ_BYTES} bytes: {more}]"))
        } else {
            more.map(|more| format!("[{more}]"))
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ReadFailure {
    Cancelled,
    Other(String),
}

/// Reads lines `first` to `first + limit - 1` of `path`, or as many of them
/// as fit in [`MAX_READ_BYTES`], and counts the lines of the whole file.
/// The file is streamed, so its size does not matter: 3.x cut every file at
/// 500,000 bytes and then paged within that.
fn read_page(
    path: &Path,
    first: usize,
    limit: Option<usize>,
    cancel: &CancellationToken,
) -> Result<Page, ReadFailure> {
    let failed = |what: &str, error: io::Error| ReadFailure::Other(format!("{what}: {error}"));
    // Looked at before it is opened: opening a named pipe waits for a
    // writer that may never come, and a device has no end.
    let meta = fs::metadata(path).map_err(|error| failed("open file", error))?;
    if !meta.is_file() {
        let what = if meta.is_dir() {
            "a directory"
        } else {
            "not a regular file"
        };
        return Err(ReadFailure::Other(format!("{} is {what}", path.display())));
    }
    let mut file = File::open(path).map_err(|error| failed("open file", error))?;

    let last_wanted = limit.map(|limit| first.saturating_add(limit - 1));
    let mut body: Vec<u8> = Vec::new();
    let (mut last, mut full, mut cut_line) = (first - 1, false, false);
    // Where in `body` the line being collected began.
    let mut line_start = 0;
    // The number of the line the next byte belongs to.
    let mut line = 1;
    let mut seen_any = false;
    let mut ends_with_newline = false;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        if cancel.is_cancelled() {
            return Err(ReadFailure::Cancelled);
        }
        let read = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(failed("read file", error)),
        };
        let chunk = &buffer[..read];
        if !seen_any && matches!(chunk, [0xFF, 0xFE, ..] | [0xFE, 0xFF, ..]) {
            return Err(ReadFailure::Other(
                "the file is UTF-16 text; chat tools read UTF-8 only".to_owned(),
            ));
        }
        if chunk.contains(&0) {
            return Err(ReadFailure::Other(
                "binary file content is not supported by chat tools; use gpterminal read for \
                 richer file analysis"
                    .to_owned(),
            ));
        }
        seen_any = true;
        ends_with_newline = chunk.ends_with(b"\n");

        let mut rest = chunk;
        while !rest.is_empty() {
            let (piece, after) = match rest.iter().position(|byte| *byte == b'\n') {
                Some(newline) => rest.split_at(newline + 1),
                None => (rest, &[][..]),
            };
            let ends_line = piece.ends_with(b"\n");
            let wanted = !full && line >= first && last_wanted.is_none_or(|last| line <= last);
            if wanted {
                if last != line {
                    line_start = body.len();
                }
                let room = MAX_READ_BYTES - body.len();
                if piece.len() <= room {
                    body.extend_from_slice(piece);
                    last = line;
                } else if line_start > 0 {
                    // The line does not fit after the ones before it: it
                    // is left whole for the next page.
                    body.truncate(line_start);
                    last = line - 1;
                    full = true;
                } else {
                    body.extend_from_slice(&piece[..room]);
                    last = line;
                    full = true;
                    cut_line = true;
                }
            }
            if ends_line {
                line += 1;
            }
            rest = after;
        }
    }
    let total = match (seen_any, ends_with_newline) {
        (false, _) => 0,
        (true, true) => line - 1,
        (true, false) => line,
    };
    if cut_line {
        drop_partial_character(&mut body);
    }
    Ok(Page {
        body: String::from_utf8_lossy(&body).into_owned(),
        last,
        total,
        full,
        cut_line,
    })
}

/// Removes the first bytes of a character whose remaining bytes fell
/// outside the page, so that the cut does not show as a broken character.
fn drop_partial_character(body: &mut Vec<u8>) {
    let tail = body.len().saturating_sub(3);
    if let Some(lead) = body[tail..].iter().rposition(|byte| byte & 0xC0 != 0x80) {
        let lead = tail + lead;
        let needed = match body[lead] {
            byte if byte >= 0xF0 => 4,
            byte if byte >= 0xE0 => 3,
            byte if byte >= 0xC0 => 2,
            _ => 1,
        };
        if body.len() - lead < needed {
            body.truncate(lead);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn page(content: &[u8], first: usize, limit: Option<usize>) -> Result<Page, ReadFailure> {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(content).unwrap();
        read_page(file.path(), first, limit, &CancellationToken::new())
    }

    #[test]
    fn the_newline_that_ends_the_last_line_does_not_start_another() {
        let two = page(b"a\nb\n", 1, None).unwrap();
        assert_eq!((two.body.as_str(), two.last, two.total), ("a\nb\n", 2, 2));
        let unterminated = page(b"a\nb", 1, None).unwrap();
        assert_eq!((unterminated.last, unterminated.total), (2, 2));
        assert_eq!(page(b"", 1, None).unwrap().total, 0);
        assert_eq!(page(b"\n", 1, None).unwrap().total, 1);
    }

    #[test]
    fn a_page_is_the_lines_asked_for_and_says_what_remains() {
        let content = b"line1\nline2\nline3\nline4\nline5\n";
        let middle = page(content, 2, Some(2)).unwrap();
        assert_eq!(middle.body, "line2\nline3\n");
        assert_eq!((middle.last, middle.total), (3, 5));
        assert_eq!(
            middle.note().as_deref(),
            Some("[2 more lines, continue with offset=4]")
        );
        let rest = page(content, 4, Some(10)).unwrap();
        assert_eq!((rest.body.as_str(), rest.last), ("line4\nline5\n", 5));
        assert_eq!(rest.note(), None);
    }

    #[test]
    fn an_offset_past_the_end_returns_no_line_and_the_real_count() {
        let past = page(b"a\nb\nc\n", 99, None).unwrap();
        assert_eq!((past.body.as_str(), past.last, past.total), ("", 98, 3));
        assert_eq!(past.note(), None);
    }

    #[test]
    fn a_file_larger_than_a_page_is_cut_between_lines_and_can_be_paged_to_its_end() {
        let line = format!("{}\n", "x".repeat(99));
        let lines = 3 * MAX_READ_BYTES / line.len() + 7;
        let content = line.repeat(lines);

        let mut first = 1;
        let mut pages = 0;
        let mut collected = String::new();
        loop {
            let page = page(content.as_bytes(), first, None).unwrap();
            assert_eq!(page.total, lines);
            assert!(page.body.len() <= MAX_READ_BYTES);
            assert!(page.body.ends_with('\n') && !page.cut_line);
            collected.push_str(&page.body);
            pages += 1;
            if page.last == page.total {
                assert_eq!(page.note(), None);
                break;
            }
            assert!(page.full);
            assert_eq!(
                page.note().unwrap(),
                format!(
                    "...[truncated at {MAX_READ_BYTES} bytes: {} more lines, continue with \
                     offset={}]",
                    lines - page.last,
                    page.last + 1
                )
            );
            first = page.last + 1;
        }
        assert_eq!(pages, 4);
        assert_eq!(collected, content);
    }

    #[test]
    fn a_line_larger_than_a_page_is_cut_on_a_character_and_the_next_line_is_reachable() {
        // Two-byte characters, placed so that the limit falls inside one.
        let long = format!("a{}", "é".repeat(MAX_READ_BYTES));
        let content = format!("{long}\nafter\n");
        let cut = page(content.as_bytes(), 1, None).unwrap();
        assert!(cut.cut_line && cut.full);
        assert_eq!(cut.body.len(), MAX_READ_BYTES - 1);
        assert!(cut.body.ends_with('é') && !cut.body.contains('\u{fffd}'));
        assert_eq!((cut.last, cut.total), (1, 2));
        assert!(
            cut.note()
                .unwrap()
                .ends_with("and was cut; 1 more line, continue with offset=2]")
        );
        assert_eq!(page(content.as_bytes(), 2, None).unwrap().body, "after\n");
    }

    #[test]
    fn content_that_is_not_text_is_refused() {
        assert!(matches!(
            page(b"ELF\0\x01\x02", 1, None),
            Err(ReadFailure::Other(message)) if message.starts_with("binary file content")
        ));
        assert!(matches!(
            page(b"\xFF\xFEh\0i\0", 1, None),
            Err(ReadFailure::Other(message)) if message.contains("UTF-16")
        ));
        let latin1 = page(b"caf\xE9\n", 1, None).unwrap();
        assert_eq!(latin1.body, "caf\u{fffd}\n");
    }

    #[test]
    fn a_cancelled_read_stops() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"text\n").unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert_eq!(
            read_page(file.path(), 1, None, &cancel),
            Err(ReadFailure::Cancelled)
        );
    }

    #[test]
    fn line_numbers_are_read_however_the_model_wrote_them() {
        let args = |json: &str| serde_json::from_str::<ReadArgs>(json);
        let read = args(r#"{"path":"a","offset":"10","limit":2.0}"#).unwrap();
        assert_eq!((read.offset, read.limit), (Some(10), Some(2)));
        let absent = args(r#"{"path":"a","offset":null}"#).unwrap();
        assert_eq!((absent.offset, absent.limit), (None, None));
        let error = args(r#"{"path":"a","offset":"ten"}"#).err().unwrap();
        assert!(
            error
                .to_string()
                .starts_with("expected a whole number, found \"ten\""),
            "{error}"
        );
        assert!(args(r#"{"path":"a","limit":1.5}"#).is_err());
    }
}
