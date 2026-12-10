//! A section heading in inline output: bold, after a blank line.

use ratatui::text::{Line, Span, Text};

use super::{Look, Render};
use crate::layout::{self, Breaks};
use crate::style::Role;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heading {
    title: String,
}

impl Heading {
    pub fn new(title: impl Into<String>) -> Heading {
        Heading {
            title: title.into(),
        }
    }
}

impl Render for Heading {
    fn render(&self, look: &Look) -> Text<'static> {
        let title = Span::styled(self.title.clone(), look.style(Role::Heading));
        let mut lines = vec![Line::default()];
        lines.extend(layout::wrap_line(
            &Line::from(title),
            look.prose_width(),
            0,
            Breaks::Words,
        ));
        lines.into()
    }
}
