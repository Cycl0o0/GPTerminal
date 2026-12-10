//! How a failure is shown:
//!
//! ```text
//! Error: no API key configured for openai
//!   hint: run `gpterminal setup` or set OPENAI_API_KEY
//! ```

use gpterminal_core::Failure;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span, Text};

use super::{Look, Render};
use crate::layout::{self, Breaks};
use crate::style::Role;

/// The most `cause:` lines shown. A longer chain repeats itself or turns
/// into a trace, and neither helps the user.
const MAX_CAUSES: usize = 2;

/// The message, what lay behind it, and the one next step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorBlock {
    message: String,
    causes: Vec<String>,
    hint: Option<String>,
}

impl ErrorBlock {
    pub fn new(message: impl Into<String>) -> ErrorBlock {
        ErrorBlock {
            message: message.into(),
            causes: Vec::new(),
            hint: None,
        }
    }

    /// Adds an underlying error. Only the first two are shown.
    pub fn cause(mut self, cause: impl Into<String>) -> ErrorBlock {
        self.causes.push(cause.into());
        self
    }

    /// The single most useful next step.
    pub fn hint(mut self, hint: impl Into<String>) -> ErrorBlock {
        self.hint = Some(hint.into());
        self
    }
}

impl From<&Failure> for ErrorBlock {
    fn from(failure: &Failure) -> ErrorBlock {
        ErrorBlock {
            message: failure.message().to_owned(),
            causes: failure.causes(),
            hint: failure.hint().map(str::to_owned),
        }
    }
}

/// `label` then `text`, with the further lines of a multi-line text and the
/// rows of a wrapped one indented under it.
fn labelled(
    lines: &mut Vec<Line<'static>>,
    look: &Look,
    indent: usize,
    label: Span<'static>,
    text: &str,
) {
    let hang = indent + 2;
    for (index, piece) in text.lines().enumerate() {
        let line = if index == 0 {
            Line::from(vec![
                Span::raw(" ".repeat(indent)),
                label.clone(),
                Span::raw(" "),
                Span::raw(piece.to_owned()),
            ])
        } else {
            Line::from(vec![
                Span::raw(" ".repeat(hang)),
                Span::raw(piece.to_owned()),
            ])
        };
        lines.extend(layout::wrap_line(
            &line,
            look.prose_width(),
            hang,
            Breaks::Words,
        ));
    }
}

impl Render for ErrorBlock {
    fn render(&self, look: &Look) -> Text<'static> {
        let mut lines = Vec::new();
        let error = look.style(Role::Danger).add_modifier(Modifier::BOLD);
        let message = if self.message.trim().is_empty() {
            "unknown error"
        } else {
            self.message.trim_end()
        };
        labelled(&mut lines, look, 0, Span::styled("Error:", error), message);
        let dim = look.style(Role::Dim);
        for cause in self.causes.iter().take(MAX_CAUSES) {
            labelled(&mut lines, look, 2, Span::styled("cause:", dim), cause);
        }
        if let Some(hint) = &self.hint {
            labelled(&mut lines, look, 2, Span::styled("hint:", dim), hint);
        }
        lines.into()
    }
}
