//! Tables that fit the width they are given.
//!
//! Columns are as wide as their content when that fits. When it does not,
//! the widest columns give up room and their cells wrap. When even that
//! would leave columns too narrow to read, the table is written as one
//! labelled record per row instead, which fits any width.

use pulldown_cmark::Alignment;
use ratatui::text::{Line, Span};

use crate::layout::{self, Breaks};

/// The styled text of one cell.
pub(super) type Cell = Vec<Span<'static>>;

/// Blank columns between two columns of the grid.
const GUTTER: usize = 2;

/// A column whose content had to be wrapped is not made narrower than this.
const NARROWEST_WRAPPED_COLUMN: usize = 8;

pub(super) fn render(
    header: &[Cell],
    rows: &[Vec<Cell>],
    alignments: &[Alignment],
    width: usize,
) -> Vec<Line<'static>> {
    let columns = rows.iter().map(Vec::len).fold(header.len(), usize::max);
    if columns == 0 {
        return Vec::new();
    }
    let natural: Vec<usize> = (0..columns)
        .map(|column| {
            rows.iter()
                .map(Vec::as_slice)
                .chain([header])
                .filter_map(|row| row.get(column))
                .map(widest_row)
                .max()
                .unwrap_or(0)
        })
        .collect();
    match fit(&natural, width.saturating_sub(GUTTER * (columns - 1))) {
        Some(widths) => grid(header, rows, alignments, &widths),
        None => records(header, rows, width),
    }
}

/// The width of a cell when nothing forces it to wrap.
fn widest_row(cell: &Cell) -> usize {
    layout::wrap(cell, usize::MAX, Breaks::Words)
        .iter()
        .map(Line::width)
        .max()
        .unwrap_or(0)
}

/// Column widths that add up to at most `available`, or `None` when that
/// would squeeze a column below [`NARROWEST_WRAPPED_COLUMN`]. Columns that
/// need less than an equal share keep their natural width; the others
/// divide what is left.
fn fit(natural: &[usize], available: usize) -> Option<Vec<usize>> {
    let mut widths = natural.to_vec();
    if natural.iter().sum::<usize>() <= available {
        return Some(widths);
    }
    let mut open: Vec<usize> = (0..natural.len()).collect();
    let mut left = available;
    loop {
        let share = left / open.len().max(1);
        let (settled, wide): (Vec<usize>, Vec<usize>) =
            open.iter().partition(|&&column| natural[column] <= share);
        if settled.is_empty() {
            if share < NARROWEST_WRAPPED_COLUMN {
                return None;
            }
            let spare = left - share * wide.len();
            for (order, &column) in wide.iter().enumerate() {
                widths[column] = share + usize::from(order < spare);
            }
            return Some(widths);
        }
        left -= settled.iter().map(|&column| natural[column]).sum::<usize>();
        open = wide;
    }
}

fn grid(
    header: &[Cell],
    rows: &[Vec<Cell>],
    alignments: &[Alignment],
    widths: &[usize],
) -> Vec<Line<'static>> {
    let wrapped = |cells: &[Cell]| -> Vec<Vec<Line<'static>>> {
        widths
            .iter()
            .enumerate()
            .map(|(column, &width)| match cells.get(column) {
                Some(cell) => layout::wrap(cell, width, Breaks::Words),
                None => Vec::new(),
            })
            .collect()
    };
    let header = wrapped(header);
    let rows: Vec<_> = rows.iter().map(|row| wrapped(row)).collect();
    // Once a cell takes several lines, rows need air between them to stay
    // apart.
    let tall = rows
        .iter()
        .chain([&header])
        .any(|row| row.iter().any(|cell| cell.len() > 1));
    let mut lines = grid_rows(&header, alignments, widths);
    for row in &rows {
        if tall {
            lines.push(Line::default());
        }
        lines.extend(grid_rows(row, alignments, widths));
    }
    lines
}

/// The lines of one table row. Padding is only ever written before a
/// cell's text, so no line ends in spaces.
fn grid_rows(
    cells: &[Vec<Line<'static>>],
    alignments: &[Alignment],
    widths: &[usize],
) -> Vec<Line<'static>> {
    let height = cells.iter().map(Vec::len).max().unwrap_or(0);
    (0..height)
        .map(|row| {
            let mut spans = Vec::new();
            let mut owed = 0;
            for (column, cell) in cells.iter().enumerate() {
                let text = cell.get(row).filter(|line| line.width() > 0);
                let Some(text) = text else {
                    owed += widths[column] + GUTTER;
                    continue;
                };
                let slack = widths[column].saturating_sub(text.width());
                let before = match alignments.get(column) {
                    Some(Alignment::Right) => slack,
                    Some(Alignment::Center) => slack / 2,
                    _ => 0,
                };
                if owed + before > 0 {
                    spans.push(Span::raw(" ".repeat(owed + before)));
                }
                spans.extend(text.spans.iter().cloned());
                owed = slack - before + GUTTER;
            }
            Line::from(spans)
        })
        .collect()
}

/// Each row as `heading: value` lines, with a blank line between rows. A
/// table of headings alone lists them.
fn records(header: &[Cell], rows: &[Vec<Cell>], width: usize) -> Vec<Line<'static>> {
    const HANG: &str = "  ";
    let room = width.saturating_sub(HANG.len());
    let mut lines = Vec::new();
    let field = |text: &[Span<'static>], lines: &mut Vec<Line<'static>>| {
        for (index, mut line) in layout::wrap(text, room, Breaks::Words)
            .into_iter()
            .enumerate()
        {
            if index > 0 {
                line.spans.insert(0, Span::raw(HANG));
            }
            lines.push(line);
        }
    };
    if rows.is_empty() {
        for heading in header {
            field(heading, &mut lines);
        }
    }
    for row in rows {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        for (column, cell) in row.iter().enumerate() {
            let mut text = header.get(column).cloned().unwrap_or_default();
            if !text.is_empty() {
                text.push(Span::raw(": "));
            }
            text.extend(cell.iter().cloned());
            field(&text, &mut lines);
        }
    }
    lines
}
