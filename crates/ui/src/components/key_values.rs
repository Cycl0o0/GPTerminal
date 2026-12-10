//! Names and their values in two aligned columns.

use ratatui::text::{Line, Span, Text};
use unicode_width::UnicodeWidthStr;

use super::{Look, Render};
use crate::ansi;
use crate::layout::{self, Breaks};
use crate::style::Role;

const GUTTER: usize = 2;
/// With fewer columns than this left for the values, each value goes under
/// its key instead of beside it.
const MIN_VALUE_WIDTH: usize = 16;

/// Keys are dim and padded to the longest; a value too long for its row
/// wraps under itself, because a path or a URL cut short is of no use.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KeyValues {
    entries: Vec<(String, Line<'static>)>,
}

impl KeyValues {
    pub fn new() -> KeyValues {
        KeyValues::default()
    }

    /// A value is one line, wrapped where the width asks for it: a line
    /// break in it is shown as `\n`.
    pub fn entry(
        &mut self,
        key: impl Into<String>,
        value: impl Into<Text<'static>>,
    ) -> &mut KeyValues {
        self.entries.push((key.into(), layout::one_line(value)));
        self
    }
}

impl Render for KeyValues {
    fn render(&self, look: &Look) -> Text<'static> {
        let dim = look.style(Role::Dim);
        let key_width = self
            .entries
            .iter()
            .map(|(key, _)| ansi::visible(key).width())
            .max()
            .unwrap_or(0);
        // A value that wraps hangs under its own column, which
        // `layout::wrap_line` gives up when the keys take half the width:
        // the values then go under their keys, unless every one fits beside
        // its key as it is.
        let room = look.width().saturating_sub(key_width + GUTTER);
        let beside = room >= MIN_VALUE_WIDTH
            && ((key_width + GUTTER) * 2 <= look.width()
                || self
                    .entries
                    .iter()
                    .all(|(_, value)| layout::line_width(value) <= room));
        let mut lines = Vec::new();
        for (key, value) in &self.entries {
            let key = Line::from(Span::styled(key.clone(), dim));
            if layout::line_width(value) == 0 {
                lines.extend(layout::wrap_line(&key, look.width(), 0, Breaks::Words));
            } else if beside {
                let mut line = layout::pad(layout::clean(&key), key_width + GUTTER);
                line.spans.extend(value.spans.iter().cloned());
                lines.extend(layout::wrap_line(
                    &line,
                    look.width(),
                    key_width + GUTTER,
                    Breaks::Words,
                ));
            } else {
                lines.extend(layout::wrap_line(&key, look.width(), 0, Breaks::Words));
                let mut line = Line::from(Span::raw(" ".repeat(GUTTER)));
                line.spans.extend(value.spans.iter().cloned());
                lines.extend(layout::wrap_line(
                    &line,
                    look.width(),
                    GUTTER,
                    Breaks::Words,
                ));
            }
        }
        lines.into()
    }
}
