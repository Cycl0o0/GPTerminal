//! The input box: text of several lines, a cursor, and what was sent before.
//!
//! The cursor moves over grapheme clusters, the unit a reader sees as one
//! character, and up and down over the rows as they are drawn, so a long
//! line that wraps is walked through row by row. Up on the first row and
//! down on the last recall earlier inputs.

use std::ops::Range;

use ratatui::style::Style;
use ratatui::text::Span;
use unicode_width::UnicodeWidthStr;

use crate::slash::history;

/// A pasted or typed tab takes this many columns.
const TAB: &str = "    ";

#[derive(Debug, Clone, Default)]
pub(crate) struct Editor {
    text: String,
    /// A byte offset into `text`, always at the start of a cluster.
    cursor: usize,
    /// Columns one row holds.
    width: usize,
    /// The column vertical movement aims for, kept while it lasts so that a
    /// short row in between does not pull the cursor to the left for good.
    aimed_column: Option<usize>,
    history: Vec<String>,
    /// Which entry of the history is shown, when one is.
    recalled: Option<usize>,
    /// What had been typed when recall began; Down past the newest entry
    /// brings it back.
    draft: String,
}

/// One row of the box as drawn: a stretch of the text without its line
/// feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Row {
    start: usize,
    end: usize,
}

/// What the view draws: the rows that fit, and where the cursor is in them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Shown {
    pub(crate) rows: Vec<String>,
    /// Row within `rows`, then the column.
    pub(crate) cursor: (usize, usize),
}

/// Byte length and columns of each cluster of `line`, which holds no control
/// character.
fn clusters(line: &str) -> Vec<(usize, usize)> {
    Span::raw(line)
        .styled_graphemes(Style::new())
        .map(|cluster| (cluster.symbol.len(), cluster.symbol.width()))
        .collect()
}

/// Text as the box keeps it: line feeds for every line ending, spaces for
/// tabs, and no other control character, which could not be drawn and would
/// reach the model unseen.
fn cleaned(text: &str) -> String {
    let mut clean = String::with_capacity(text.len());
    let mut after_return = false;
    for character in text.chars() {
        match character {
            '\n' if after_return => {}
            '\n' | '\r' => clean.push('\n'),
            '\t' => clean.push_str(TAB),
            other if other.is_control() => {}
            other => clean.push(other),
        }
        after_return = character == '\r';
    }
    clean
}

impl Editor {
    /// An empty box that recalls `history`, oldest first. The entries come
    /// from a file and are held to what the box itself would have kept.
    pub(crate) fn new(history: Vec<String>) -> Editor {
        Editor {
            width: usize::MAX,
            history: history.iter().map(|entry| cleaned(entry)).collect(),
            ..Editor::default()
        }
    }

    pub(crate) fn set_width(&mut self, width: usize) {
        self.width = width.max(1);
    }

    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    pub(crate) fn cursor(&self) -> usize {
        self.cursor
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub(crate) fn history(&self) -> &[String] {
        &self.history
    }

    /// Empties the box and returns what it held.
    pub(crate) fn take(&mut self) -> String {
        self.cursor = 0;
        self.aimed_column = None;
        self.recalled = None;
        self.draft.clear();
        std::mem::take(&mut self.text)
    }

    pub(crate) fn clear(&mut self) {
        self.take();
    }

    /// Adds `entry` to what Up recalls, as [`history::remember`] keeps it.
    /// Returns whether the history changed.
    pub(crate) fn remember(&mut self, entry: &str) -> bool {
        history::remember(&mut self.history, entry)
    }

    pub(crate) fn insert(&mut self, text: &str) {
        let text = cleaned(text);
        self.text.insert_str(self.cursor, &text);
        self.cursor += text.len();
        self.aimed_column = None;
    }

    /// Puts `with` in place of `range` and the cursor after it.
    pub(crate) fn replace(&mut self, range: Range<usize>, with: &str) {
        let with = cleaned(with);
        self.cursor = range.start + with.len();
        self.text.replace_range(range, &with);
        self.aimed_column = None;
    }

    pub(crate) fn backspace(&mut self) {
        let start = self.previous_boundary();
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
        self.aimed_column = None;
    }

    pub(crate) fn delete(&mut self) {
        let end = self.next_boundary();
        self.text.replace_range(self.cursor..end, "");
        self.aimed_column = None;
    }

    pub(crate) fn delete_word_left(&mut self) {
        let start = self.word_start();
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
        self.aimed_column = None;
    }

    pub(crate) fn delete_to_line_end(&mut self) {
        let end = self.line_end();
        // At the end of a line the line feed goes, joining the next line.
        let end = if end == self.cursor {
            self.next_boundary()
        } else {
            end
        };
        self.text.replace_range(self.cursor..end, "");
        self.aimed_column = None;
    }

    pub(crate) fn left(&mut self) {
        self.cursor = self.previous_boundary();
        self.aimed_column = None;
    }

    pub(crate) fn right(&mut self) {
        self.cursor = self.next_boundary();
        self.aimed_column = None;
    }

    pub(crate) fn word_left(&mut self) {
        self.cursor = self.word_start();
        self.aimed_column = None;
    }

    pub(crate) fn word_right(&mut self) {
        let rest = &self.text[self.cursor..];
        let spaces = rest.len() - rest.trim_start().len();
        let word = rest[spaces..]
            .find(char::is_whitespace)
            .unwrap_or(rest.len() - spaces);
        self.cursor += spaces + word;
        self.aimed_column = None;
    }

    pub(crate) fn move_to_line_start(&mut self) {
        self.cursor = self.text[..self.cursor]
            .rfind('\n')
            .map_or(0, |feed| feed + 1);
        self.aimed_column = None;
    }

    pub(crate) fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |feed| self.cursor + feed)
    }

    pub(crate) fn move_to_line_end(&mut self) {
        self.cursor = self.line_end();
        self.aimed_column = None;
    }

    /// One row up, or the previous input when the cursor is on the first
    /// row.
    pub(crate) fn up(&mut self) {
        let rows = self.rows();
        let row = self.cursor_row(&rows);
        if row == 0 {
            self.recall_older();
        } else {
            self.move_to_row(&rows, row, row - 1);
        }
    }

    /// One row down, or the next input when the cursor is on the last row.
    pub(crate) fn down(&mut self) {
        let rows = self.rows();
        let row = self.cursor_row(&rows);
        if row + 1 == rows.len() {
            self.recall_newer();
        } else {
            self.move_to_row(&rows, row, row + 1);
        }
    }

    /// At most `max_rows` rows around the cursor.
    pub(crate) fn shown(&self, max_rows: usize) -> Shown {
        let rows = self.rows();
        let row = self.cursor_row(&rows);
        let column = self.text[rows[row].start..self.cursor].width();
        let max_rows = max_rows.max(1);
        let first = (row + 1).saturating_sub(max_rows);
        let first = first.min(rows.len().saturating_sub(max_rows));
        Shown {
            rows: rows
                .iter()
                .skip(first)
                .take(max_rows)
                .map(|row| self.text[row.start..row.end].to_owned())
                .collect(),
            cursor: (row - first, column),
        }
    }

    /// How many rows the text takes at the current width.
    pub(crate) fn row_count(&self) -> usize {
        self.rows().len()
    }

    fn rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        let mut line_start = 0;
        for line in self.text.split('\n') {
            let mut start = line_start;
            let mut at = line_start;
            let mut used = 0;
            for (length, columns) in clusters(line) {
                if used > 0 && used + columns > self.width {
                    rows.push(Row { start, end: at });
                    start = at;
                    used = 0;
                }
                used += columns;
                at += length;
            }
            rows.push(Row {
                start,
                end: line_start + line.len(),
            });
            line_start += line.len() + 1;
        }
        rows
    }

    /// The row the cursor is drawn in. Where a long line wraps, the end of
    /// one row and the start of the next are the same offset: the cursor
    /// belongs to the later row there.
    fn cursor_row(&self, rows: &[Row]) -> usize {
        rows.iter()
            .rposition(|row| row.start <= self.cursor)
            .unwrap_or(0)
    }

    fn move_to_row(&mut self, rows: &[Row], from: usize, to: usize) {
        let column = self
            .aimed_column
            .unwrap_or_else(|| self.text[rows[from].start..self.cursor].width());
        let target = rows[to];
        let mut at = target.start;
        let mut used = 0;
        let mut last = 0;
        for (length, columns) in clusters(&self.text[target.start..target.end]) {
            if used + columns > column {
                break;
            }
            used += columns;
            at += length;
            last = length;
        }
        // The end of a wrapped row is the start of the next one; stay on
        // the row that was asked for.
        let wraps = rows
            .get(to + 1)
            .is_some_and(|next| next.start == target.end);
        if wraps && at == target.end {
            at -= last;
        }
        self.cursor = at;
        self.aimed_column = Some(column);
    }

    fn recall_older(&mut self) {
        let older = match self.recalled {
            None if self.history.is_empty() => return,
            None => {
                self.draft = self.text.clone();
                self.history.len() - 1
            }
            Some(0) => return,
            Some(shown) => shown - 1,
        };
        self.show_recalled(Some(older));
    }

    fn recall_newer(&mut self) {
        let Some(shown) = self.recalled else {
            return;
        };
        let newer = Some(shown + 1).filter(|next| *next < self.history.len());
        self.show_recalled(newer);
    }

    fn show_recalled(&mut self, entry: Option<usize>) {
        self.text = match entry {
            Some(entry) => self.history[entry].clone(),
            None => std::mem::take(&mut self.draft),
        };
        self.recalled = entry;
        self.cursor = self.text.len();
        self.aimed_column = None;
    }

    fn previous_boundary(&self) -> usize {
        let before = &self.text[..self.cursor];
        let line_start = before.rfind('\n').map_or(0, |feed| feed + 1);
        if line_start == self.cursor {
            // Over the line feed, when there is a line before this one.
            return self.cursor.saturating_sub(1);
        }
        let last = clusters(&before[line_start..])
            .last()
            .map_or(0, |(length, _)| *length);
        self.cursor - last
    }

    fn next_boundary(&self) -> usize {
        let after = &self.text[self.cursor..];
        if after.starts_with('\n') {
            return self.cursor + 1;
        }
        let line = after.split('\n').next().unwrap_or_default();
        let first = clusters(line).first().map_or(0, |(length, _)| *length);
        self.cursor + first
    }

    fn word_start(&self) -> usize {
        let before = self.text[..self.cursor].trim_end();
        before
            .char_indices()
            .rev()
            .find(|(_, character)| character.is_whitespace())
            .map_or(0, |(index, space)| index + space.len_utf8())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor(text: &str) -> Editor {
        let mut editor = Editor::new(Vec::new());
        editor.insert(text);
        editor
    }

    #[test]
    fn typing_goes_in_at_the_cursor() {
        let mut editor = editor("helo");
        editor.left();
        editor.insert("l");
        assert_eq!(editor.text(), "hello");
        assert_eq!(editor.cursor(), 4);
    }

    #[test]
    fn the_cursor_steps_over_whole_clusters() {
        // A letter with a combining accent, and a flag of two code points.
        let mut editor = editor("e\u{301}🇫🇷x");
        editor.left();
        editor.left();
        assert_eq!(&editor.text()[editor.cursor()..], "🇫🇷x");
        editor.backspace();
        assert_eq!(editor.text(), "🇫🇷x");
        editor.delete();
        assert_eq!(editor.text(), "x");
    }

    #[test]
    fn pasted_text_keeps_its_lines_and_loses_what_cannot_be_drawn() {
        let editor = editor("one\r\ntwo\rthree\tx\u{1b}[31m\u{7}");
        assert_eq!(editor.text(), "one\ntwo\nthree    x[31m");
    }

    #[test]
    fn backspace_at_the_start_of_a_line_joins_it_to_the_one_before() {
        let mut editor = editor("ab\ncd");
        editor.move_to_line_start();
        editor.backspace();
        assert_eq!(editor.text(), "abcd");
        assert_eq!(editor.cursor(), 2);
    }

    #[test]
    fn words_are_deleted_and_stepped_over_whole() {
        let mut editor = editor("fix the  failing test");
        editor.delete_word_left();
        assert_eq!(editor.text(), "fix the  failing ");
        editor.word_left();
        assert_eq!(&editor.text()[editor.cursor()..], "failing ");
        editor.word_left();
        editor.word_left();
        assert_eq!(editor.cursor(), 0);
        editor.word_right();
        assert_eq!(&editor.text()[..editor.cursor()], "fix");
    }

    #[test]
    fn deleting_to_the_end_of_a_line_stops_at_the_line_feed_then_takes_it() {
        let mut editor = editor("one two\nthree");
        editor.move_to_line_start();
        editor.up();
        editor.word_right();
        editor.delete_to_line_end();
        assert_eq!(editor.text(), "one\nthree");
        editor.delete_to_line_end();
        assert_eq!(editor.text(), "onethree");
    }

    #[test]
    fn a_long_line_wraps_and_the_cursor_walks_its_rows() {
        let mut editor = editor("abcdefghij");
        editor.set_width(4);
        assert_eq!(
            editor.shown(8),
            Shown {
                rows: vec!["abcd".into(), "efgh".into(), "ij".into()],
                cursor: (2, 2),
            }
        );
        editor.up();
        assert_eq!(editor.shown(8).cursor, (1, 2));
        editor.up();
        assert_eq!(editor.shown(8).cursor, (0, 2));
        editor.down();
        editor.down();
        assert_eq!(editor.shown(8).cursor, (2, 2));
    }

    #[test]
    fn vertical_movement_remembers_its_column_across_a_short_row() {
        let mut editor = editor("abcdef\nxy\nuvwxyz");
        editor.up();
        assert_eq!(editor.shown(8).cursor, (1, 2));
        editor.up();
        assert_eq!(editor.shown(8).cursor, (0, 6));
    }

    #[test]
    fn a_wide_character_never_straddles_two_rows() {
        let mut editor = editor("a日本語");
        editor.set_width(4);
        assert_eq!(editor.shown(8).rows, ["a日", "本語"]);
        assert_eq!(editor.row_count(), 2);
    }

    #[test]
    fn the_view_follows_the_cursor_when_the_text_is_taller() {
        let mut editor = editor("1\n2\n3\n4\n5");
        assert_eq!(editor.shown(2).rows, ["4", "5"]);
        assert_eq!(editor.shown(2).cursor, (1, 1));
        editor.up();
        editor.up();
        editor.up();
        let shown = editor.shown(2);
        assert_eq!(shown.rows, ["1", "2"]);
        assert_eq!(shown.cursor, (1, 1));
    }

    #[test]
    fn up_and_down_at_the_edges_walk_the_history_and_come_back_to_the_draft() {
        let mut editor = Editor::new(vec!["first".into(), "second".into()]);
        editor.insert("draft");
        editor.up();
        assert_eq!(editor.text(), "second");
        editor.up();
        assert_eq!(editor.text(), "first");
        editor.up();
        assert_eq!(editor.text(), "first", "there is nothing older");
        editor.down();
        editor.down();
        assert_eq!(editor.text(), "draft");
        editor.down();
        assert_eq!(editor.text(), "draft");
    }

    #[test]
    fn the_history_skips_blanks_and_repeats_and_keeps_a_thousand() {
        let mut editor = Editor::new(Vec::new());
        assert!(editor.remember("one"));
        assert!(!editor.remember("one"));
        assert!(!editor.remember("  \n"));
        for index in 0..history::LIMIT {
            editor.remember(&format!("entry {index}"));
        }
        assert_eq!(editor.history().len(), history::LIMIT);
        assert_eq!(editor.history()[0], "entry 0");
        editor.remember("newest");
        assert_eq!(editor.history()[0], "entry 1");
        assert_eq!(editor.history().last().unwrap(), "newest");
    }

    #[test]
    fn taking_the_text_ends_a_recall() {
        let mut editor = Editor::new(vec!["old".into()]);
        editor.up();
        assert_eq!(editor.take(), "old");
        assert!(editor.is_empty());
        editor.insert("new");
        editor.up();
        assert_eq!(editor.text(), "old");
        editor.down();
        assert_eq!(editor.text(), "new");
    }

    #[test]
    fn a_completion_replaces_the_word_it_completes() {
        let mut editor = editor("/mo now");
        editor.replace(0..3, "/model ");
        assert_eq!(editor.text(), "/model  now");
        assert_eq!(editor.cursor(), 7);
    }
}
