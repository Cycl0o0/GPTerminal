//! How a command about to run is shown, everywhere:
//!
//! ```text
//!   $ sudo apt install neovim
//!   risk  needs confirmation: uses sudo
//! ```

use ratatui::text::{Line, Span, Text};

use super::{Look, Render};
use crate::ansi;
use crate::layout::{self, Breaks};
use crate::style::Role;

/// What the local policy decided about the command. This is the decision
/// that gates execution; the card states it in words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Policy {
    /// Allowed, and proven to only inspect state.
    ReadOnly,
    Allowed,
    NeedsConfirmation,
    /// Denied: it will not run in any mode.
    Blocked,
}

impl Policy {
    fn words(self) -> &'static str {
        match self {
            Policy::ReadOnly => "allowed, read-only",
            Policy::Allowed => "allowed",
            Policy::NeedsConfirmation => "needs confirmation",
            Policy::Blocked => "blocked",
        }
    }

    fn role(self) -> Role {
        match self {
            Policy::ReadOnly | Policy::Allowed => Role::Body,
            Policy::NeedsConfirmation => Role::Caution,
            Policy::Blocked => Role::Danger,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Advisory {
    score: u8,
    level: String,
    summary: String,
}

/// The command in full, the policy's decision with its reasons, and a
/// model's risk assessment when there is one.
///
/// The command is never shortened: what the user approves is exactly what
/// they were shown. A long line wraps and a multi-line script keeps its
/// lines.
///
/// A control character in the command is written as an escape such as `\t`.
/// A command can hold those same two characters as typed text, so a card
/// with any escape in it doubles every backslash and says so in a `note`
/// line: no two commands share a card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandCard {
    command: String,
    policy: Option<(Policy, Vec<String>)>,
    advisory: Option<Advisory>,
}

impl CommandCard {
    pub fn new(command: impl Into<String>) -> CommandCard {
        CommandCard {
            command: command.into(),
            policy: None,
            advisory: None,
        }
    }

    /// The local policy's decision and the reasons it gave.
    pub fn policy(
        mut self,
        policy: Policy,
        reasons: impl IntoIterator<Item = impl Into<String>>,
    ) -> CommandCard {
        self.policy = Some((policy, reasons.into_iter().map(Into::into).collect()));
        self
    }

    /// A model's opinion: a score out of ten, its level in a word, and a
    /// one-line summary. It is shown under the policy line and labelled as
    /// advisory, because it decides nothing.
    pub fn advisory(
        mut self,
        score: u8,
        level: impl Into<String>,
        summary: impl Into<String>,
    ) -> CommandCard {
        self.advisory = Some(Advisory {
            score,
            level: level.into(),
            summary: summary.into(),
        });
        self
    }
}

const INDENT: &str = "  ";
/// Lines of a script after the first, and wrapped rows, sit under the
/// command's first character, past the `$ `.
const COMMAND_HANG: usize = 4;

impl Render for CommandCard {
    fn render(&self, look: &Look) -> Text<'static> {
        let dim = look.style(Role::Dim);
        let command = look.style(Role::Command);
        let mut lines = Vec::new();
        // Split at line feeds only, so the carriage return of a CRLF line
        // ending, which a shell would take as part of the command, shows.
        // An empty command still gets its `$` row: there is always something
        // to point at when the question that follows asks about it.
        let script = self.command.strip_suffix('\n').unwrap_or(&self.command);
        let escaped = script.split('\n').any(ansi::has_hazard);
        for (index, piece) in script.split('\n').enumerate() {
            let lead = if index == 0 {
                vec![Span::raw(INDENT), Span::styled("$ ", dim)]
            } else {
                vec![Span::raw(" ".repeat(COMMAND_HANG))]
            };
            let piece = if escaped {
                ansi::unambiguous(piece).into_owned()
            } else {
                piece.to_owned()
            };
            let mut line = Line::from(lead);
            line.spans.push(Span::styled(piece, command));
            lines.extend(layout::wrap_line(
                &line,
                look.width(),
                COMMAND_HANG,
                Breaks::Anywhere,
            ));
        }
        if escaped {
            let label = "note  ";
            let line = Line::from(vec![
                Span::raw(INDENT),
                Span::styled(label, dim),
                Span::raw("control characters are shown as escapes, each backslash as \\\\"),
            ]);
            lines.extend(layout::wrap_line(
                &line,
                look.width(),
                INDENT.len() + label.len(),
                Breaks::Words,
            ));
        }
        if let Some((policy, reasons)) = &self.policy {
            let label = "risk  ";
            let mut line = Line::from(vec![
                Span::raw(INDENT),
                Span::styled(label, dim),
                Span::styled(policy.words(), look.style(policy.role())),
            ]);
            if !reasons.is_empty() {
                line.spans
                    .push(Span::raw(format!(": {}", reasons.join("; "))));
            }
            lines.extend(layout::wrap_line(
                &line,
                look.width(),
                INDENT.len() + label.len(),
                Breaks::Words,
            ));
        }
        if let Some(advisory) = &self.advisory {
            let label = "advisory  ";
            let separator = look.glyphs.info;
            let mut opinion = format!("{}/10 {}", advisory.score.min(10), advisory.level);
            if !advisory.summary.is_empty() {
                opinion.push_str(&format!(" {separator} {}", advisory.summary));
            }
            let line = Line::from(vec![
                Span::raw(INDENT),
                Span::styled(label, dim),
                Span::styled(opinion, dim),
            ]);
            lines.extend(layout::wrap_line(
                &line,
                look.width(),
                INDENT.len() + label.len(),
                Breaks::Words,
            ));
        }
        lines.into()
    }
}
