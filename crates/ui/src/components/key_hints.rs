//! `enter send · alt+enter newline · esc cancel`: the keys an interactive
//! surface takes, shown wherever one is open.

use ratatui::text::{Line, Span, Text};

use super::{Look, Render};
use crate::layout;
use crate::style::Role;

/// Keys and what they do, most important first.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KeyHints {
    hints: Vec<(String, String)>,
}

impl KeyHints {
    pub fn new<K: Into<String>, A: Into<String>>(
        hints: impl IntoIterator<Item = (K, A)>,
    ) -> KeyHints {
        KeyHints {
            hints: hints
                .into_iter()
                .map(|(key, action)| (key.into(), action.into()))
                .collect(),
        }
    }

    /// The hints on one line. Those that do not fit the width are left out,
    /// last first, so the line never wraps under a footer or a prompt.
    pub fn line(&self, look: &Look) -> Line<'static> {
        let dim = look.style(Role::Dim);
        let mut line = Line::default();
        for (key, action) in &self.hints {
            let mut longer = line.clone();
            if !longer.spans.is_empty() {
                longer
                    .spans
                    .push(Span::styled(format!(" {} ", look.glyphs.info), dim));
            }
            longer.spans.extend([
                Span::styled(key.clone(), look.style(Role::Key)),
                Span::styled(format!(" {action}"), dim),
            ]);
            if layout::line_width(&longer) > look.width() {
                break;
            }
            line = longer;
        }
        line
    }
}

impl Render for KeyHints {
    fn render(&self, look: &Look) -> Text<'static> {
        self.line(look).into()
    }
}
