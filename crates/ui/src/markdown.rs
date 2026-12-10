//! Markdown as styled terminal text.
//!
//! Model answers are markdown, and they arrive a few characters at a time.
//! [`render`] draws a finished document; [`MarkdownStream`] draws one that
//! is still being written, and the two give the same lines for the same
//! text, so nothing jumps when an answer completes.
//!
//! That rules out anything a later part of the text could change in an
//! earlier one. The one place markdown has that is a link by reference: it
//! is resolved only by a definition written before it. A definition that
//! comes after a link that used it is drawn as a dim line of its own, so
//! the address is shown either way.
//!
//! Prose is wrapped to [`Caps::prose_width`]; code and tables may use the
//! stream's whole width. Lines never carry padding on the right, so a
//! cursor drawn after the last line sits next to the text.

use std::borrow::Cow;

use gpterminal_core::settings::ThemeMode;
use ratatui::text::Line;

use crate::style::{Caps, Glyphs, Theme};

mod document;
mod stream;
mod table;

#[cfg(test)]
mod tests;

pub use stream::MarkdownStream;

/// Draws a whole markdown document for a stream.
pub fn render(text: &str, caps: &Caps, mode: ThemeMode) -> Vec<Line<'static>> {
    let canvas = Canvas::new(caps, mode);
    let reading = document::Reading {
        canvas: &canvas,
        references: &document::References::default(),
        memory: &mut document::CodeMemory::default(),
        resume: None,
        live: false,
    };
    let mut lines = Vec::new();
    for block in document::lay_out(&line_feeds(text), reading).blocks {
        if block.lines.is_empty() {
            continue;
        }
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        lines.extend(block.lines);
    }
    lines
}

/// `text` with a line feed for every line ending. Markdown also ends a line
/// at a carriage return, alone or before a line feed; with those replaced,
/// nothing that looks for the lines of a source has to know.
fn line_feeds(text: &str) -> Cow<'_, str> {
    if text.contains('\r') {
        Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(text)
    }
}

/// What a document is drawn with and how much room it has.
#[derive(Debug, Clone, Copy)]
struct Canvas {
    caps: Caps,
    mode: ThemeMode,
    theme: Theme,
    glyphs: &'static Glyphs,
}

impl Canvas {
    fn new(caps: &Caps, mode: ThemeMode) -> Canvas {
        Canvas {
            caps: *caps,
            mode,
            theme: caps.theme(mode),
            glyphs: caps.glyphs(),
        }
    }

    /// Columns for prose that starts `indent` columns in.
    fn prose(&self, indent: usize) -> usize {
        usize::from(self.caps.prose_width()).saturating_sub(indent)
    }

    /// Columns for code and tables that start `indent` columns in.
    fn full(&self, indent: usize) -> usize {
        usize::from(self.caps.width).saturating_sub(indent)
    }
}
