//! Unified diffs: reading one that git, another tool or
//! `gpterminal_core::diff` wrote, and drawing it.

use gpterminal_core::settings::ThemeMode;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use similar::{Algorithm, DiffOp};

use crate::layout::{self, Breaks};
use crate::style::{Caps, Glyphs, Role, Theme};

#[cfg(test)]
mod tests;

/// Unchanged lines kept on each side of a change when one with more
/// context is drawn.
const CONTEXT: usize = 3;

/// Lines longer than this are not compared word by word.
const LONGEST_COMPARED_LINE: usize = 2000;

/// How much of a removed and an added line must match for the words that
/// differ to be emphasised. Below it the lines are unrelated and emphasis
/// would mark nearly everything.
const SIMILAR_ENOUGH: f32 = 0.5;

/// A hunk header that starts past this line is not believed. No file is
/// that long, and with the bound, line numbers counted up from a header
/// that someone else wrote cannot overflow.
const LAST_LINE: usize = 1 << 30;

const NO_NEWLINE: &str = " No newline at end of file";

/// Columns the text of a line keeps beside its number at the least. The
/// longest number a diff that was read can have leaves this many of the
/// narrowest stream.
const NARROWEST_TEXT: usize = 8;

/// The changes to one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    /// Relative, with `/` separators. `None` when the file did not exist.
    pub old_path: Option<String>,
    /// `None` when the file is deleted.
    pub new_path: Option<String>,
    pub hunks: Vec<Hunk>,
    /// A diff read from a tool that reported binary content, which has no
    /// hunks to show.
    pub binary: bool,
    /// A diff read from git that reported a change of the file's mode.
    pub mode: Option<ModeChange>,
}

/// A change of a file's permission bits, which git reports apart from the
/// file's content: `0o100644` to `0o100755` for a file made executable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeChange {
    pub old: u32,
    pub new: u32,
}

/// A run of changed lines with the unchanged lines around them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    /// Number of the first old line, or of the line before the hunk when it
    /// holds no old line, as the `@@` header writes it.
    pub old_start: usize,
    pub old_len: usize,
    pub new_start: usize,
    pub new_len: usize,
    /// What follows the second `@@` in a diff that was read: usually the
    /// enclosing function.
    pub heading: String,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: LineKind,
    /// Without the line feed.
    pub text: String,
    /// The line is the last of its file and has no line feed after it.
    pub no_newline: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    Context,
    Added,
    Removed,
}

impl LineKind {
    fn sign(self) -> &'static str {
        match self {
            LineKind::Context => " ",
            LineKind::Added => "+",
            LineKind::Removed => "-",
        }
    }
}

impl FileDiff {
    /// Nothing differs: not the content, not the name, not the mode, not
    /// whether the file exists.
    pub fn is_empty(&self) -> bool {
        self.hunks.is_empty()
            && self.old_path == self.new_path
            && !self.binary
            && self.mode.is_none()
    }

    /// The path to show for the file: the new one unless it was deleted.
    pub fn path(&self) -> &str {
        self.new_path
            .as_deref()
            .or(self.old_path.as_deref())
            .unwrap_or_default()
    }

    /// Lines added and lines removed.
    pub fn stat(&self) -> (usize, usize) {
        let count = |kind| {
            self.hunks
                .iter()
                .flat_map(|hunk| &hunk.lines)
                .filter(|line| line.kind == kind)
                .count()
        };
        (count(LineKind::Added), count(LineKind::Removed))
    }
}

impl Hunk {
    fn header(&self) -> String {
        let range = |start: usize, len: usize| match len {
            1 => start.to_string(),
            _ => format!("{start},{len}"),
        };
        let mut header = format!(
            "@@ -{} +{} @@",
            range(self.old_start, self.old_len),
            range(self.new_start, self.new_len)
        );
        if !self.heading.is_empty() {
            header.push(' ');
            header.push_str(&self.heading);
        }
        header
    }

    /// The numbers of the first old and new line in the hunk. The fields
    /// are public, so nothing bounds them here and the sums must not
    /// overflow.
    fn first_lines(&self) -> (usize, usize) {
        (
            self.old_start
                .saturating_add(usize::from(self.old_len == 0)),
            self.new_start
                .saturating_add(usize::from(self.new_len == 0)),
        )
    }

    /// The number after that of the last line the hunk holds on either
    /// side.
    fn end(&self) -> usize {
        let old = self.old_start.saturating_add(self.old_len);
        let new = self.new_start.saturating_add(self.new_len);
        old.max(new)
    }
}

/// Reads unified diff text, as git, `diff -u` or [`FileDiff`]'s `Display`
/// write it. Lines that are not part of a diff are skipped, so text that
/// holds no diff at all gives an empty list.
///
/// The reader is for showing a diff, so it would rather show a line than
/// lose it. A hunk whose header counts fewer lines than follow it, as the
/// hunks models write often do, keeps them all. The combined diff git
/// prints for a merge, where every line has a sign for each parent, is read
/// as the change it makes to the result: a line any parent loses is
/// removed, a line new to any parent is added.
pub fn parse(text: &str) -> Vec<FileDiff> {
    let mut files: Vec<FileDiff> = Vec::new();
    // A `diff --git` line opens a file whose `---` and `+++` lines, when it
    // has any, then only fill in the paths.
    let mut awaiting_paths = false;
    let mut old_mode = None;
    let mut lines = text.split('\n').peekable();
    while let Some(raw) = lines.next() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(names) = line.strip_prefix("diff --git ") {
            let (old_path, new_path) = git_header_paths(names);
            files.push(FileDiff {
                old_path,
                new_path,
                hunks: Vec::new(),
                binary: false,
                mode: None,
            });
            awaiting_paths = true;
            old_mode = None;
        } else if let Some(old) = line.strip_prefix("--- ")
            && let Some(new) = lines
                .peek()
                .copied()
                .and_then(|next| next.strip_prefix("+++ "))
        {
            let old_path = read_header_path(old, "a/");
            let new_path = read_header_path(new.strip_suffix('\r').unwrap_or(new), "b/");
            lines.next();
            match files.last_mut() {
                Some(file) if awaiting_paths => {
                    file.old_path = old_path;
                    file.new_path = new_path;
                }
                _ => files.push(FileDiff {
                    old_path,
                    new_path,
                    hunks: Vec::new(),
                    binary: false,
                    mode: None,
                }),
            }
            awaiting_paths = false;
        } else if let Some(file) = files.last_mut() {
            if let Some((mut hunk, columns)) = read_hunk_header(line) {
                hunk.read_lines(&mut lines, columns);
                file.hunks.push(hunk);
            } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
                file.binary = true;
            } else if awaiting_paths {
                read_git_extended_header(line, file, &mut old_mode);
            }
        }
    }
    files
}

/// The two paths of `a/<old> b/<new>`. They are only unambiguous when the
/// names are equal or quoted; a rename's own header lines correct the rest.
fn git_header_paths(names: &str) -> (Option<String>, Option<String>) {
    let (old, new) = if names.starts_with('"') {
        let (old, rest) = unquote(names);
        (old, read_name(rest.trim_start()))
    } else {
        // Equal names put the separating space exactly in the middle, which
        // is the only way to split a name that itself holds ` b/`.
        let middle = names.len() / 2;
        let halves = names.split_at_checked(middle).filter(|(old, new)| {
            new.strip_prefix(' ').map(|new| strip(new, "b/")) == Some(strip(old, "a/"))
        });
        let (old, new) = halves
            .or_else(|| names.split_at_checked(names.find(" b/")?))
            .unwrap_or((names, names));
        (old.to_owned(), new.trim_start().to_owned())
    };
    (Some(strip(&old, "a/")), Some(strip(&new, "b/")))
}

/// `old_mode` holds the mode an `old mode` line gave until the `new mode`
/// line that completes the change.
fn read_git_extended_header(line: &str, file: &mut FileDiff, old_mode: &mut Option<u32>) {
    let mode = |text: &str| u32::from_str_radix(text.trim(), 8).ok();
    if line.starts_with("new file mode ") {
        file.old_path = None;
    } else if line.starts_with("deleted file mode ") {
        file.new_path = None;
    } else if let Some(path) = line.strip_prefix("rename from ") {
        file.old_path = Some(read_name(path));
    } else if let Some(path) = line.strip_prefix("rename to ") {
        file.new_path = Some(read_name(path));
    } else if let Some(old) = line.strip_prefix("old mode ") {
        *old_mode = mode(old);
    } else if let Some(new) = line.strip_prefix("new mode ")
        && let (Some(old), Some(new)) = (old_mode.take(), mode(new))
    {
        file.mode = Some(ModeChange { old, new });
    }
}

fn read_header_path(field: &str, prefix: &str) -> Option<String> {
    // `diff -u` writes a timestamp after a tab; git writes a bare tab after
    // a name with spaces.
    let name = match field.starts_with('"') {
        true => unquote(field).0,
        false => field.split('\t').next().unwrap_or(field).to_owned(),
    };
    (name != "/dev/null").then(|| strip(&name, prefix))
}

fn read_name(field: &str) -> String {
    match field.starts_with('"') {
        true => unquote(field).0,
        false => field.to_owned(),
    }
}

fn strip(name: &str, prefix: &str) -> String {
    name.strip_prefix(prefix).unwrap_or(name).to_owned()
}

/// Reads a C-quoted name from the start of `text`, giving the name and what
/// follows the closing quote.
fn unquote(text: &str) -> (String, &str) {
    let mut bytes = Vec::new();
    let mut chars = text.char_indices().skip(1);
    let mut rest = "";
    while let Some((at, c)) = chars.next() {
        match c {
            '"' => {
                rest = &text[at + 1..];
                break;
            }
            '\\' => match chars.next() {
                Some((_, 't')) => bytes.push(b'\t'),
                Some((_, 'n')) => bytes.push(b'\n'),
                Some((_, 'r')) => bytes.push(b'\r'),
                Some((_, digit @ '0'..='3')) => {
                    let mut byte = digit as u8 - b'0';
                    for _ in 0..2 {
                        if let Some((_, digit @ '0'..='7')) = chars.next() {
                            byte = byte * 8 + (digit as u8 - b'0');
                        }
                    }
                    bytes.push(byte);
                }
                Some((_, other)) => bytes.extend(other.encode_utf8(&mut [0; 4]).bytes()),
                None => {}
            },
            c => bytes.extend(c.encode_utf8(&mut [0; 4]).bytes()),
        }
    }
    (String::from_utf8_lossy(&bytes).into_owned(), rest)
}

/// Reads a hunk header: the hunk, still without its lines, and how many
/// columns of signs each of its lines begins with. That is one, except in a
/// combined diff, whose header has an `@` more and an old range more for
/// each further parent. The first parent's range is the one kept.
fn read_hunk_header(line: &str) -> Option<(Hunk, usize)> {
    let marks = line.bytes().take_while(|&byte| byte == b'@').count();
    let columns = marks.checked_sub(1).filter(|&columns| columns > 0)?;
    let (marks, rest) = line.split_at(marks);
    let (ranges, heading) = rest.strip_prefix(' ')?.split_once(&format!(" {marks}"))?;
    let range = |field: &str| -> Option<(usize, usize)> {
        let (start, len) = match field.split_once(',') {
            Some((start, len)) => (start.parse().ok()?, len.parse().ok()?),
            None => (field.parse().ok()?, 1),
        };
        (start <= LAST_LINE).then_some((start, len))
    };
    let mut fields = ranges.split(' ');
    let mut old = None;
    for _ in 0..columns {
        let parent = range(fields.next()?.strip_prefix('-')?)?;
        old.get_or_insert(parent);
    }
    let (old_start, old_len) = old?;
    let (new_start, new_len) = range(fields.next()?.strip_prefix('+')?)?;
    if fields.next().is_some() {
        return None;
    }
    Some((
        Hunk {
            old_start,
            old_len,
            new_start,
            new_len,
            heading: heading.trim().to_owned(),
            lines: Vec::new(),
        },
        columns,
    ))
}

impl Hunk {
    /// Takes the hunk's lines from the input, each of which begins with
    /// `columns` signs.
    ///
    /// While the lengths in the header are not used up, whatever has the
    /// signs of a line is one, so a removed line that reads `-- x` is not
    /// taken for the next file's header. After that the header is no longer
    /// believed over the text: lines that still have the signs are kept,
    /// up to one that does open the next file or that ends a mailed patch.
    /// The lengths then say what was read, as they do for a hunk cut short.
    fn read_lines<'a>(
        &mut self,
        input: &mut std::iter::Peekable<impl Iterator<Item = &'a str> + Clone>,
        columns: usize,
    ) {
        let (mut old_left, mut new_left) = (self.old_len, self.new_len);
        while let Some(&raw) = input.peek() {
            if raw.starts_with('\\') {
                if let Some(last) = self.lines.last_mut() {
                    last.no_newline = true;
                }
                input.next();
                continue;
            }
            let counted = old_left > 0 || new_left > 0;
            let signs = raw
                .as_bytes()
                .get(..columns)
                .filter(|signs| signs.iter().all(|sign| matches!(sign, b' ' | b'+' | b'-')));
            let Some(signs) = signs else {
                // Some tools drop the single space of an empty context line.
                // The empty piece after the input's last line feed is not one.
                if !(counted && raw.is_empty()) {
                    break;
                }
                input.next();
                if input.peek().is_none() {
                    break;
                }
                old_left = old_left.saturating_sub(1);
                new_left = new_left.saturating_sub(1);
                self.lines.push(DiffLine {
                    kind: LineKind::Context,
                    text: String::new(),
                    no_newline: false,
                });
                continue;
            };
            if !counted {
                let opens_file = raw.starts_with("--- ")
                    && input
                        .clone()
                        .nth(1)
                        .is_some_and(|next| next.starts_with("+++ "));
                if opens_file || raw.trim_end_matches('\r') == "-- " {
                    break;
                }
            }
            input.next();
            let removed = signs.contains(&b'-');
            let kind = match (removed, signs.contains(&b'+')) {
                (true, _) => LineKind::Removed,
                (false, true) => LineKind::Added,
                (false, false) => LineKind::Context,
            };
            // The lengths count the first parent's lines and the result's.
            if signs[0] == b'-' || (signs[0] == b' ' && !removed) {
                old_left = old_left.saturating_sub(1);
            }
            if !removed {
                new_left = new_left.saturating_sub(1);
            }
            self.lines.push(DiffLine {
                kind,
                text: raw[columns..].to_owned(),
                no_newline: false,
            });
        }
        let count = |absent| self.lines.iter().filter(|line| line.kind != absent).count();
        (self.old_len, self.new_len) = (count(LineKind::Added), count(LineKind::Removed));
    }
}

/// What stands to the left of each line of a drawn diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gutter {
    /// The `+` and `-` signs only.
    Signs,
    /// The line's number in its own version of the file, then the sign.
    LineNumbers,
}

/// Draws diffs for a stream: per file a header with the path and the count
/// of added and removed lines, then its hunks. Long lines continue on the
/// next row, and a long stretch of unchanged lines is reduced to the few
/// next to a change and a count of the rest.
///
/// A sign stands before every row of a changed line, the rows a long line
/// continues on included, so the diff reads the same without colour.
pub fn render(
    files: &[FileDiff],
    caps: &Caps,
    mode: ThemeMode,
    gutter: Gutter,
) -> Vec<Line<'static>> {
    let pen = Pen {
        theme: caps.theme(mode),
        glyphs: caps.glyphs(),
        minus: if caps.unicode { "\u{2212}" } else { "-" },
        width: usize::from(caps.width),
    };
    let mut out = Vec::new();
    for file in files {
        if !out.is_empty() {
            out.push(Line::default());
        }
        pen.file(file, gutter, &mut out);
    }
    out
}

struct Pen {
    theme: Theme,
    glyphs: &'static Glyphs,
    minus: &'static str,
    width: usize,
}

impl Pen {
    fn file(&self, file: &FileDiff, gutter: Gutter, out: &mut Vec<Line<'static>>) {
        out.extend(layout::wrap(&self.title(file), self.width, Breaks::Words));
        let number_width = match gutter {
            Gutter::Signs => 0,
            Gutter::LineNumbers => file
                .hunks
                .iter()
                .map(Hunk::end)
                .max()
                .map_or(0, |end| end.saturating_sub(1).to_string().len()),
        };
        // Numbers no file has, in a hunk put together by hand, are left out
        // rather than let them take the room of the text.
        let number_width = match prefix_width(number_width) + NARROWEST_TEXT > self.width {
            true => 0,
            false => number_width,
        };
        let dim = self.theme.style(Role::Dim);
        for hunk in &file.hunks {
            let header = Span::styled(layout::visible(&hunk.header(), 0).into_owned(), dim);
            out.extend(layout::wrap(&[header], self.width, Breaks::Anywhere));
            self.hunk(hunk, number_width, out);
        }
    }

    fn title(&self, file: &FileDiff) -> Vec<Span<'static>> {
        let dim = self.theme.style(Role::Dim);
        let mut title = vec![Span::styled(
            layout::visible(file.path(), 0).into_owned(),
            self.theme.style(Role::Strong),
        )];
        let note = match (&file.old_path, &file.new_path) {
            (None, Some(_)) => Some("new file".to_owned()),
            (Some(_), None) => Some("deleted".to_owned()),
            (Some(old), Some(new)) if old != new => {
                Some(format!("renamed from {}", layout::visible(old, 0)))
            }
            _ => None,
        };
        let mode = file
            .mode
            .map(|mode| format!("mode {:o} to {:o}", mode.old, mode.new));
        let binary = file.binary.then(|| "binary".to_owned());
        for note in [note, mode, binary].into_iter().flatten() {
            title.push(Span::raw("  "));
            title.push(Span::styled(note, dim));
        }
        let (added, removed) = file.stat();
        if added + removed > 0 {
            title.push(Span::raw(" "));
        }
        if added > 0 {
            title.push(Span::raw(" "));
            title.push(Span::styled(
                format!("+{added}"),
                self.theme.style(Role::Success),
            ));
        }
        if removed > 0 {
            title.push(Span::raw(" "));
            title.push(Span::styled(
                format!("{}{removed}", self.minus),
                self.theme.style(Role::Danger),
            ));
        }
        title
    }

    fn hunk(&self, hunk: &Hunk, number_width: usize, out: &mut Vec<Line<'static>>) {
        let (mut old_number, mut new_number) = hunk.first_lines();
        let lines = &hunk.lines;
        let mut at = 0;
        while at < lines.len() {
            let run = lines[at..]
                .iter()
                .take_while(|line| line.kind == lines[at].kind)
                .count();
            match lines[at].kind {
                LineKind::Context => {
                    let hidden = folded(run, at == 0, at + run == lines.len());
                    for (offset, line) in lines[at..at + run].iter().enumerate() {
                        if hidden.contains(&offset) {
                            if offset == hidden.start {
                                self.fold(hidden.len(), number_width, out);
                            }
                            continue;
                        }
                        let text = vec![Span::raw(layout::visible(&line.text, 0).into_owned())];
                        let number = new_number.saturating_add(offset);
                        self.row(line, number, text, number_width, out);
                    }
                    old_number = old_number.saturating_add(run);
                    new_number = new_number.saturating_add(run);
                    at += run;
                }
                LineKind::Removed => {
                    let removed = &lines[at..at + run];
                    let added_run = lines[at + run..]
                        .iter()
                        .take_while(|line| line.kind == LineKind::Added)
                        .count();
                    let added = &lines[at + run..at + run + added_run];
                    let pairs: Vec<Option<(Vec<bool>, Vec<bool>)>> = (0..run.max(added_run))
                        .map(|i| changed_words(&removed.get(i)?.text, &added.get(i)?.text))
                        .collect();
                    for (i, line) in removed.iter().enumerate() {
                        let marks = pairs[i].as_ref().map(|(old, _)| old.as_slice());
                        let text = self.changed(line, marks);
                        let number = old_number.saturating_add(i);
                        self.row(line, number, text, number_width, out);
                    }
                    for (i, line) in added.iter().enumerate() {
                        let marks = pairs[i].as_ref().map(|(_, new)| new.as_slice());
                        let text = self.changed(line, marks);
                        let number = new_number.saturating_add(i);
                        self.row(line, number, text, number_width, out);
                    }
                    old_number = old_number.saturating_add(run);
                    new_number = new_number.saturating_add(added_run);
                    at += run + added_run;
                }
                LineKind::Added => {
                    for (i, line) in lines[at..at + run].iter().enumerate() {
                        let text = self.changed(line, None);
                        let number = new_number.saturating_add(i);
                        self.row(line, number, text, number_width, out);
                    }
                    new_number = new_number.saturating_add(run);
                    at += run;
                }
            }
        }
    }

    fn fold(&self, count: usize, number_width: usize, out: &mut Vec<Line<'static>>) {
        let indent = " ".repeat(prefix_width(number_width));
        let ellipsis = self.glyphs.ellipsis;
        self.note(format!("{indent}{ellipsis} {count} unchanged lines"), out);
    }

    /// A row that is about the diff, not part of the file.
    fn note(&self, text: String, out: &mut Vec<Line<'static>>) {
        let note = Span::styled(text, self.theme.style(Role::Dim));
        out.extend(layout::wrap(&[note], self.width, Breaks::Words));
    }

    fn style(&self, kind: LineKind) -> Style {
        match kind {
            LineKind::Context => self.theme.style(Role::Body),
            LineKind::Added => self.theme.style(Role::Success),
            LineKind::Removed => self.theme.style(Role::Danger),
        }
    }

    /// The text of an added or removed line. `marks` flags, word by word,
    /// what differs from the line it replaces or is replaced by.
    fn changed(&self, line: &DiffLine, marks: Option<&[bool]>) -> Vec<Span<'static>> {
        let style = self.style(line.kind);
        let Some(marks) = marks else {
            return vec![Span::styled(
                layout::visible(&line.text, 0).into_owned(),
                style,
            )];
        };
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut column = 0;
        for (word, &differs) in words(&line.text).iter().zip(marks) {
            let style = match differs {
                true => style.add_modifier(Modifier::BOLD),
                false => style,
            };
            let text = layout::visible(word, column);
            column += layout::width(&text);
            match spans.last_mut() {
                Some(span) if span.style == style => span.content.to_mut().push_str(&text),
                _ => spans.push(Span::styled(text.into_owned(), style)),
            }
        }
        spans
    }

    /// One line of the diff: number, sign, text, and under them the rest of
    /// the text when it is longer than the row. Each of those rows repeats
    /// the sign: without colour a blank there would read as an unchanged
    /// line.
    fn row(
        &self,
        line: &DiffLine,
        number: usize,
        text: Vec<Span<'static>>,
        number_width: usize,
        out: &mut Vec<Line<'static>>,
    ) {
        let dim = self.theme.style(Role::Dim);
        let prefix_width = prefix_width(number_width);
        let room = self.width.saturating_sub(prefix_width);
        let number = match number_width {
            0 => None,
            digits => Some(Span::styled(format!("{number:>digits$} "), dim)),
        };
        for (index, row) in layout::wrap(&text, room, Breaks::Anywhere)
            .into_iter()
            .enumerate()
        {
            let mut spans = Vec::with_capacity(row.spans.len() + 2);
            if index == 0 {
                spans.extend(number.clone());
            } else if prefix_width > 1 {
                spans.push(Span::raw(" ".repeat(prefix_width - 1)));
            }
            spans.push(Span::styled(line.kind.sign(), self.style(line.kind)));
            spans.extend(row.spans);
            out.push(Line::from(spans));
        }
        if line.no_newline {
            let indent = " ".repeat(prefix_width - 1);
            self.note(format!("{indent}\\{NO_NEWLINE}"), out);
        }
    }
}

/// Columns before the text of a line: the sign, and when lines are numbered
/// the number and a space.
fn prefix_width(number_width: usize) -> usize {
    match number_width {
        0 => 1,
        digits => digits + 2,
    }
}

/// The part of a run of `len` unchanged lines that is replaced by one line
/// saying how many they are: all but [`CONTEXT`] lines next to each change
/// the run touches. `leads` and `trails` say the run opens or closes its
/// hunk and so has no change on that side. A hunk made here never has more
/// context than that; one read from `git diff -U20` does.
fn folded(len: usize, leads: bool, trails: bool) -> std::ops::Range<usize> {
    let hidden = match (leads, trails) {
        (true, true) => 0..0,
        (true, false) => 0..len.saturating_sub(CONTEXT),
        (false, true) => CONTEXT..len,
        (false, false) => CONTEXT..len.saturating_sub(CONTEXT),
    };
    // One line saying that one line is hidden would save nothing.
    if hidden.len() < 2 { 0..0 } else { hidden }
}

/// The pieces a line is compared by: a word, a run of spaces, or a single
/// other character.
fn words(line: &str) -> Vec<&str> {
    #[derive(PartialEq)]
    enum Class {
        Word,
        Space,
        Other,
    }
    let class = |c: char| match c {
        c if c.is_alphanumeric() || c == '_' => Class::Word,
        c if c.is_whitespace() => Class::Space,
        _ => Class::Other,
    };
    let mut words = Vec::new();
    let mut start = 0;
    let mut previous: Option<Class> = None;
    for (at, c) in line.char_indices() {
        let current = class(c);
        let joins = previous
            .as_ref()
            .is_some_and(|previous| *previous == current && current != Class::Other);
        if !joins && at > start {
            words.push(&line[start..at]);
            start = at;
        }
        previous = Some(current);
    }
    if start < line.len() {
        words.push(&line[start..]);
    }
    words
}

/// For a removed line and the added line that takes its place, which words
/// of each are not in the other. `None` when the two have too little in
/// common for that to say anything.
fn changed_words(old: &str, new: &str) -> Option<(Vec<bool>, Vec<bool>)> {
    if old.len() > LONGEST_COMPARED_LINE || new.len() > LONGEST_COMPARED_LINE {
        return None;
    }
    let (old_words, new_words) = (words(old), words(new));
    let ops = similar::capture_diff_slices(Algorithm::Myers, &old_words, &new_words);
    if similar::diff_ratio(&ops, old_words.len(), new_words.len()) < SIMILAR_ENOUGH {
        return None;
    }
    let mut old_marks = vec![false; old_words.len()];
    let mut new_marks = vec![false; new_words.len()];
    for op in ops {
        if !matches!(op, DiffOp::Equal { .. }) {
            old_marks[op.old_range()].fill(true);
            new_marks[op.new_range()].fill(true);
        }
    }
    Some((old_marks, new_marks))
}
