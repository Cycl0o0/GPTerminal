//! Rows in aligned columns: no borders, a dim header, two spaces between
//! columns.

use ratatui::text::{Line, Span, Text};

use super::key_values::KeyValues;
use super::{Look, Render};
use crate::layout;
use crate::style::Role;

const GUTTER: usize = 2;
/// The least a column is squeezed to when its header is shorter than this.
const MIN_COLUMN: usize = 8;

/// On a terminal too narrow for every column the widest ones are shortened
/// with an ellipsis, except the columns kept whole; when even that does not
/// fit, each row becomes a short list of `header  value` lines. Output that
/// is not going to a terminal is never shortened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    header: Vec<String>,
    rows: Vec<Vec<Line<'static>>>,
    /// Columns never shortened: what a reader types back, such as a name.
    whole: Vec<usize>,
}

impl Table {
    pub fn new(header: impl IntoIterator<Item = impl Into<String>>) -> Table {
        Table {
            header: header.into_iter().map(Into::into).collect(),
            rows: Vec::new(),
            whole: Vec::new(),
        }
    }

    /// Keeps `columns` whole: the rows become records before any of them
    /// is cut.
    pub fn whole(mut self, columns: impl IntoIterator<Item = usize>) -> Table {
        self.whole.extend(columns);
        self
    }

    /// A cell is one line: a line break in it is shown as `\n`.
    pub fn row(&mut self, cells: impl IntoIterator<Item = impl Into<Text<'static>>>) -> &mut Table {
        self.rows
            .push(cells.into_iter().map(layout::one_line).collect());
        self
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    fn header_cell(&self, column: usize, look: &Look) -> Line<'static> {
        let name = self.header.get(column).cloned().unwrap_or_default();
        Line::from(Span::styled(name, look.style(Role::Dim)))
    }

    /// Each row as its own block of `header  value` lines.
    fn records(&self, look: &Look) -> Text<'static> {
        let mut lines = Vec::new();
        for (index, row) in self.rows.iter().enumerate() {
            if index > 0 {
                lines.push(Line::default());
            }
            let mut record = KeyValues::new();
            for (column, cell) in row.iter().enumerate() {
                let name = self.header.get(column).cloned().unwrap_or_default();
                record.entry(name, cell.clone());
            }
            lines.extend(record.render(look).lines);
        }
        lines.into()
    }
}

impl Render for Table {
    fn render(&self, look: &Look) -> Text<'static> {
        let columns = self
            .rows
            .iter()
            .map(Vec::len)
            .chain([self.header.len()])
            .max()
            .unwrap_or(0);
        let mut widths: Vec<usize> = (0..columns)
            .map(|column| {
                self.rows
                    .iter()
                    .filter_map(|row| row.get(column))
                    .map(layout::line_width)
                    .chain([layout::line_width(&self.header_cell(column, look))])
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        // A column keeps its whole header, and enough of its cells to tell
        // rows apart; a column kept whole keeps everything.
        let floors: Vec<usize> = (0..columns)
            .map(|column| {
                if self.whole.contains(&column) {
                    return widths[column];
                }
                let header = layout::line_width(&self.header_cell(column, look));
                widths[column].min(header.max(MIN_COLUMN))
            })
            .collect();
        let gutters = GUTTER * columns.saturating_sub(1);
        let mut total = widths.iter().sum::<usize>() + gutters;
        while total > look.width() {
            let widest = (0..columns)
                .filter(|&column| widths[column] > floors[column])
                .max_by_key(|&column| widths[column]);
            let Some(column) = widest else {
                return self.records(look);
            };
            widths[column] -= 1;
            total -= 1;
        }

        let fit = |cells: Vec<Line<'static>>| -> Line<'static> {
            // Nothing is written after the last cell that has text: padding
            // there would only be trailing spaces.
            let filled = cells
                .iter()
                .rposition(|cell| layout::line_width(cell) > 0)
                .map_or(0, |last| last + 1);
            let mut line = Line::default();
            for (column, cell) in cells.iter().take(filled).enumerate() {
                let cell = layout::truncate(cell, widths[column], look.glyphs.ellipsis);
                let cell = if column + 1 < filled {
                    layout::pad(cell, widths[column] + GUTTER)
                } else {
                    cell
                };
                line.spans.extend(cell.spans);
            }
            line
        };
        let mut lines = vec![fit((0..columns)
            .map(|column| self.header_cell(column, look))
            .collect())];
        for row in &self.rows {
            lines.push(fit((0..columns)
                .map(|column| row.get(column).cloned().unwrap_or_default())
                .collect()));
        }
        lines.into()
    }
}
