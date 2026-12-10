//! The one-line outcome: `✓ saved 3 files`, `! config file missing`,
//! `✗ build failed`.

use ratatui::text::{Line, Span, Text};
use unicode_width::UnicodeWidthStr;

use super::{Look, Render};
use crate::layout::{self, Breaks};
use crate::style::Role;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Success,
    Caution,
    Failure,
    Info,
}

/// A glyph and a message. The message starts lower-case and has no trailing
/// period; the glyph says what kind of line it is whether or not there is
/// colour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    kind: Kind,
    message: String,
}

impl Status {
    fn new(kind: Kind, message: impl Into<String>) -> Status {
        Status {
            kind,
            message: message.into(),
        }
    }

    /// Something was done.
    pub fn success(message: impl Into<String>) -> Status {
        Status::new(Kind::Success, message)
    }

    /// Something needs the user's attention but nothing failed.
    pub fn caution(message: impl Into<String>) -> Status {
        Status::new(Kind::Caution, message)
    }

    /// Something failed.
    pub fn failure(message: impl Into<String>) -> Status {
        Status::new(Kind::Failure, message)
    }

    /// A note: context the user did not ask for and may ignore.
    pub fn info(message: impl Into<String>) -> Status {
        Status::new(Kind::Info, message)
    }
}

impl Render for Status {
    fn render(&self, look: &Look) -> Text<'static> {
        let (glyph, glyph_role, message_role) = match self.kind {
            Kind::Success => (look.glyphs.success, Role::Success, Role::Body),
            Kind::Caution => (look.glyphs.caution, Role::Caution, Role::Body),
            Kind::Failure => (look.glyphs.failure, Role::Danger, Role::Body),
            Kind::Info => (look.glyphs.info, Role::Dim, Role::Dim),
        };
        let line = Line::from(vec![
            Span::styled(glyph, look.style(glyph_role)),
            Span::raw(" "),
            Span::styled(self.message.clone(), look.style(message_role)),
        ]);
        layout::wrap_line(&line, look.prose_width(), glyph.width() + 1, Breaks::Words).into()
    }
}
