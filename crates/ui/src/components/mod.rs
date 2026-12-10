//! The standard components: the only way to produce a status line, an error
//! block, a command card, a prompt, a list, a table or a spinner.
//!
//! Components that only show something implement [`Render`]: they turn into
//! styled text for a [`Look`], which a [`Printer`](crate::term::Printer)
//! writes inline and the full-screen interfaces place in their own layout.
//! Components that ask something take the [`Term`](crate::term::Term) and
//! return the answer. They block the calling thread until the user answers,
//! so asynchronous code calls them from a blocking task;
//! [`Term::interrupt`](crate::term::Term::interrupt) ends one from outside.

use gpterminal_core::settings::ThemeMode;
use ratatui::style::Style;
use ratatui::text::Text;

use crate::style::{Caps, Glyphs, Role, Theme};

mod choice;
mod command_card;
mod error_block;
mod heading;
mod input;
mod key_hints;
mod key_values;
mod select;
mod spinner;
mod status;
mod table;
#[cfg(test)]
mod tests;

pub use crate::term::Dismissed;
pub use choice::{Answer, Choice, ChoicePrompt, Reason};
pub use command_card::{CommandCard, Policy};
pub use error_block::ErrorBlock;
pub use heading::Heading;
pub use input::{SecretInput, TextInput};
pub use key_hints::KeyHints;
pub use key_values::KeyValues;
pub use select::Select;
pub use spinner::Spinner;
pub use status::Status;
pub use table::Table;

/// What Esc does at a prompt, as its key hint and the record it leaves say.
/// The prompt returns [`Dismissed::Escaped`] either way; its caller decides
/// where that leads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Escape {
    /// The prompt stands alone, or ends the flow it is part of.
    #[default]
    Cancel,
    /// The prompt is a step of a flow, and Esc returns to the step before.
    Back,
}

impl Escape {
    fn hint(self) -> &'static str {
        match self {
            Escape::Cancel => "cancel",
            Escape::Back => "back",
        }
    }

    /// What the record of a prompt dismissed for `why` says.
    fn record(self, why: Dismissed) -> String {
        match (self, why) {
            (Escape::Back, Dismissed::Escaped) => "back".to_owned(),
            _ => why.to_string(),
        }
    }
}

/// What a component needs to know to draw itself.
#[derive(Debug, Clone, Copy)]
pub struct Look {
    pub theme: Theme,
    pub glyphs: &'static Glyphs,
    /// `None` when nothing limits the length of a line.
    width: Option<usize>,
}

impl Look {
    /// The look for a stream. Output that is not going to a terminal has no
    /// width: a log file or the next program in a pipeline gets whole lines,
    /// never wrapped or truncated ones.
    pub fn new(caps: &Caps, mode: ThemeMode) -> Look {
        Look {
            theme: caps.theme(mode),
            glyphs: caps.glyphs(),
            width: caps.tty.then_some(usize::from(caps.width)),
        }
    }

    /// The look for an area `width` columns wide.
    pub fn sized(theme: Theme, glyphs: &'static Glyphs, width: usize) -> Look {
        Look {
            theme,
            glyphs,
            width: Some(width),
        }
    }

    /// The columns available; `usize::MAX` when there is no limit.
    pub fn width(&self) -> usize {
        self.width.unwrap_or(usize::MAX)
    }

    /// The columns sentences wrap at: the width, but no wider than is
    /// comfortable to read.
    pub fn prose_width(&self) -> usize {
        self.width.map_or(usize::MAX, |width| {
            width.min(usize::from(Caps::MAX_PROSE_WIDTH))
        })
    }

    pub fn style(&self, role: Role) -> Style {
        self.theme.style(role)
    }
}

/// A component that shows something and asks nothing.
pub trait Render {
    fn render(&self, look: &Look) -> Text<'static>;
}
