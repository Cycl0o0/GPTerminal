//! Measuring, cleaning and breaking styled text by terminal columns.
//!
//! Everything here counts what the terminal draws, not bytes or `char`s: a
//! CJK ideograph or an emoji takes two columns, a combining mark none. Text
//! is cut between grapheme clusters only, so an accent never loses its
//! letter, and a flag or a family emoji joined from several code points is
//! never halved.
//!
//! What is measured is what the printer will write: control characters and
//! bidirectional overrides count as the escapes they are shown as (see
//! [`ansi::visible`]).

use std::borrow::Cow;

use ratatui::style::Style;
use ratatui::text::{Line, Span, StyledGrapheme, Text};
use unicode_width::UnicodeWidthStr;

use crate::ansi;

#[cfg(test)]
mod tests;

/// Columns between tab stops in code and diffs.
const TAB_WIDTH: usize = 4;

/// Where a line may be broken when it does not fit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Breaks {
    /// At spaces, and between East Asian wide characters, which are written
    /// without spaces. The spaces a row was broken at belong to neither
    /// row. A word longer than a row is split where the row ends.
    Words,
    /// Wherever the row is full, keeping every character. For code, diffs
    /// and commands, where spaces are content: nothing is dropped at a
    /// break, so a break never hides whether a space was there.
    Anywhere,
}

/// The columns `text` takes on a terminal.
pub fn width(text: &str) -> usize {
    ansi::visible(text).width()
}

/// The columns `line` takes on a terminal.
pub fn line_width(line: &Line<'_>) -> usize {
    line.spans.iter().map(|span| width(&span.content)).sum()
}

/// `text` for a block that keeps its columns (code, a diff, a table): tabs
/// become spaces up to the next tab stop, counted from `column`, and every
/// other character that would move the cursor or reorder the text is
/// spelled out as [`ansi::visible`] spells it.
///
/// Rendered text comes from models, files and command output. Printing an
/// escape character from it would let that text restyle or rewrite the
/// screen, and a bidirectional override would show a reviewer code in a
/// different order from the one that runs. Both stay visible instead.
pub fn visible(text: &str, column: usize) -> Cow<'_, str> {
    if !text.contains('\t') {
        return ansi::visible(text);
    }
    let mut out = String::with_capacity(text.len() + 8);
    let mut column = column;
    for (index, piece) in text.split('\t').enumerate() {
        if index > 0 {
            let fill = TAB_WIDTH - column % TAB_WIDTH;
            out.extend(std::iter::repeat_n(' ', fill));
            column += fill;
        }
        let piece = ansi::visible(piece);
        column += piece.width();
        out.push_str(&piece);
    }
    Cow::Owned(out)
}

/// The line with control characters made visible, a tab included: the form
/// for text that is one line of the interface and not a block of columns.
pub fn clean(line: &Line<'_>) -> Line<'static> {
    Line {
        style: line.style,
        alignment: line.alignment,
        spans: line
            .spans
            .iter()
            .map(|span| Span::styled(ansi::visible(&span.content).into_owned(), span.style))
            .collect(),
    }
}

/// `text` as the one line it stands for.
///
/// A `Line` made straight from a string is split at the string's line breaks
/// and the breaks are dropped, which glues the pieces together. Here a break
/// stays in the line, where it is shown as `\n` like any other control
/// character.
pub fn one_line<'a>(text: impl Into<Text<'a>>) -> Line<'a> {
    let text = text.into();
    let mut spans = Vec::new();
    for (index, line) in text.lines.into_iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw("\n"));
        }
        let style = text.style.patch(line.style);
        spans.extend(line.spans.into_iter().map(|mut span| {
            span.style = style.patch(span.style);
            span
        }));
    }
    Line::from(spans)
}

/// The byte offsets at which the grapheme clusters of `text` start. A letter
/// with its accents, a flag, an emoji joined from several code points are
/// each one cluster: the unit a cursor steps over and Backspace deletes.
pub(crate) fn cluster_starts(text: &str) -> Vec<usize> {
    let span = Span::raw(text);
    let mut starts = Vec::new();
    let mut at = 0;
    for cluster in span.styled_graphemes(Style::new()) {
        // Control characters are left out of the clusters; stepping over
        // them here keeps the offsets true.
        at += text[at..]
            .chars()
            .take_while(|c| c.is_control())
            .map(char::len_utf8)
            .sum::<usize>();
        starts.push(at);
        at += cluster.symbol.len();
    }
    starts
}

/// The line cut to at most `width` columns, ending in `ellipsis` when
/// something was cut.
pub fn truncate(line: &Line<'_>, width: usize, ellipsis: &str) -> Line<'static> {
    let line = clean(line);
    if line.width() <= width {
        return line;
    }
    let ellipsis = if ellipsis.width() <= width {
        ellipsis
    } else {
        ""
    };
    let room = width - ellipsis.width();
    let mut used = 0;
    let mut kept: Vec<StyledGrapheme<'_>> = Vec::new();
    for cell in line.styled_graphemes(Style::new()) {
        used += cell.symbol.width();
        if used > room {
            break;
        }
        kept.push(cell);
    }
    while kept.last().is_some_and(|cell| cell.symbol == " ") {
        kept.pop();
    }
    let style = kept.last().map(|cell| cell.style).unwrap_or_default();
    let mut cut = joined(kept.iter().map(|cell| (cell.symbol, cell.style)));
    if !ellipsis.is_empty() {
        cut.spans.push(Span::styled(ellipsis.to_owned(), style));
    }
    cut
}

/// The line padded with spaces to `width` columns; unchanged when it is
/// already that wide.
pub fn pad(mut line: Line<'static>, width: usize) -> Line<'static> {
    let missing = width.saturating_sub(line_width(&line));
    if missing > 0 {
        line.spans.push(Span::raw(" ".repeat(missing)));
    }
    line
}

/// Breaks `spans` into rows of at most `width` columns. A line feed forces
/// a new row. Always returns at least one row.
///
/// The spans are taken as they are, so apart from line feeds they must be
/// clean already ([`visible`]). A unit wider than `width` (a wide character
/// in a one-column space) gets a row of its own rather than being dropped.
pub fn wrap(spans: &[Span<'_>], width: usize, breaks: Breaks) -> Vec<Line<'static>> {
    rows(spans, width, width, breaks)
}

/// The line, [cleaned](clean), in rows of at most `width` columns. Rows
/// after the first are indented by `hang` columns.
pub fn wrap_line(line: &Line<'_>, width: usize, hang: usize, breaks: Breaks) -> Vec<Line<'static>> {
    let line = clean(line);
    if line.width() <= width {
        return vec![line];
    }
    // An indent that leaves less than half the width for text costs more
    // than it explains.
    let hang = if hang.saturating_mul(2) > width {
        0
    } else {
        hang
    };
    let spans: Vec<Span<'_>> = line
        .spans
        .iter()
        .map(|span| Span::styled(&*span.content, line.style.patch(span.style)))
        .collect();
    let mut rows = rows(&spans, width, width - hang, breaks);
    if hang > 0 {
        for row in rows.iter_mut().skip(1) {
            row.spans.insert(0, Span::raw(" ".repeat(hang)));
        }
    }
    rows
}

/// One unit a row is made of: a grapheme cluster, or a line feed.
struct Cell<'a> {
    text: &'a str,
    style: Style,
    width: usize,
}

impl Cell<'_> {
    const FEED: &'static str = "\n";

    fn is_space(&self) -> bool {
        self.text == " "
    }
}

/// Rows of at most `first` columns for the first and `rest` for the others.
fn rows(spans: &[Span<'_>], first: usize, rest: usize, breaks: Breaks) -> Vec<Line<'static>> {
    // The text between line feeds, one span per piece; `None` is a feed.
    let pieces: Vec<Option<Span<'_>>> = spans
        .iter()
        .flat_map(|span| {
            span.content
                .split(Cell::FEED)
                .enumerate()
                .flat_map(|(index, piece)| {
                    let feed = (index > 0).then_some(None);
                    feed.into_iter()
                        .chain([Some(Span::styled(piece, span.style))])
                })
        })
        .collect();
    let mut cells: Vec<Cell<'_>> = Vec::new();
    for piece in &pieces {
        match piece {
            Some(span) => cells.extend(span.styled_graphemes(Style::new()).map(|cluster| Cell {
                text: cluster.symbol,
                style: cluster.style,
                width: cluster.symbol.width(),
            })),
            None => cells.push(Cell {
                text: Cell::FEED,
                style: Style::new(),
                width: 0,
            }),
        }
    }

    let rest = rest.max(1);
    let at_words = breaks == Breaks::Words;
    let columns = |cells: &[Cell<'_>]| cells.iter().map(|cell| cell.width).sum::<usize>();
    let after_spaces = |mut at: usize| {
        while at_words && at < cells.len() && cells[at].is_space() {
            at += 1;
        }
        at
    };
    let mut rows = Vec::new();
    let mut limit = first.max(1);
    let mut start = 0;
    let mut used = 0;
    // Where the row would end if it had to be broken now.
    let mut soft = None;
    // The text ended with the row before: nothing is left for another.
    let mut closed = false;
    let mut i = 0;
    while i < cells.len() {
        let cell = &cells[i];
        if cell.text == Cell::FEED {
            rows.push(row(&cells[start..i], at_words));
            limit = rest;
            start = after_spaces(i + 1);
            used = 0;
            soft = None;
            closed = false;
            i = start;
            continue;
        }
        if at_words && i > start {
            let previous = &cells[i - 1];
            let opens_gap = cell.is_space() && !previous.is_space();
            let between_wide =
                !cell.is_space() && !previous.is_space() && may_break_between(previous, cell);
            if opens_gap || between_wide {
                soft = Some(i);
            }
        }
        if used + cell.width > limit && i > start {
            // The word in progress moves to the next row whole when it has
            // room there; one that has outgrown that row is split here.
            let end = soft
                .filter(|soft| {
                    let carried = after_spaces(*soft).min(i);
                    columns(&cells[carried..i]) + cell.width <= rest
                })
                .unwrap_or(i);
            rows.push(row(&cells[start..end], at_words));
            limit = rest;
            start = after_spaces(end);
            i = i.max(start);
            used = columns(&cells[start..i]);
            soft = None;
            closed = start == cells.len();
            continue;
        }
        used += cell.width;
        i += 1;
    }
    if !closed || rows.is_empty() {
        rows.push(row(&cells[start..], at_words));
    }
    rows
}

fn row(cells: &[Cell<'_>], trim: bool) -> Line<'static> {
    let mut cells = cells;
    if trim {
        while let [rest @ .., last] = cells
            && last.is_space()
        {
            cells = rest;
        }
    }
    joined(cells.iter().map(|cell| (cell.text, cell.style)))
}

/// A line of `pieces`, neighbours of one style in one span.
fn joined<'a>(pieces: impl Iterator<Item = (&'a str, Style)>) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (text, style) in pieces {
        match spans.last_mut() {
            Some(last) if last.style == style => last.content.to_mut().push_str(text),
            _ => spans.push(Span::styled(text.to_owned(), style)),
        }
    }
    Line::from(spans)
}

/// Text in Chinese, Japanese and Korean has no spaces, so a row may end
/// between any two wide characters, except that closing punctuation stays
/// with what it closes and opening punctuation with what it opens.
fn may_break_between(before: &Cell<'_>, after: &Cell<'_>) -> bool {
    const NOT_BEFORE: &str = ",.:;?!)]}、。，．・：；？！）］｝〉》」』】〕〗〙〛’”»ー";
    const NOT_AFTER: &str = "([{（［｛〈《「『【〔〖〘〚‘“«";
    let first = |cell: &Cell<'_>| cell.text.chars().next();
    (before.width == 2 || after.width == 2)
        && first(after).is_none_or(|c| !NOT_BEFORE.contains(c))
        && first(before).is_none_or(|c| !NOT_AFTER.contains(c))
}
