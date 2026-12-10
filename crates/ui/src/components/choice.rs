//! The one prompt for every approval:
//!
//! ```text
//!   Run it?  [y] yes  [N] no  [e] edit  [?] explain
//! ```
//!
//! One key answers; no Enter is needed. Everything that is not a clear
//! answer is "no": Esc, Ctrl-C, a key that is not offered, a terminal that
//! hangs up, no terminal at all. Once answered, the prompt is replaced by a
//! one-line record of the answer.
//!
//! [`ChoicePrompt::ask`] does all of that inline. A surface with its own
//! screen and event loop, the full-screen interface, shows
//! [`ChoicePrompt::line`], passes its key presses to
//! [`ChoicePrompt::answer`] and keeps [`ChoicePrompt::record`], so the keys
//! and the fail-closed rules are the same code everywhere.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};

use super::{Escape, Look};
use crate::ansi;
use crate::layout::{self, Breaks};
use crate::style::Role;
use crate::term::{Dismissed, Frame, Input, Interaction, Term};

/// The answers a prompt can offer. The key for each is the same in every
/// command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Choice {
    Yes,
    No,
    Edit,
    Always,
    Diff,
    Explain,
    /// Stop the whole run, where "no" only skips one step of it.
    Quit,
}

impl Choice {
    pub fn key(self) -> char {
        match self {
            Choice::Yes => 'y',
            Choice::No => 'n',
            Choice::Edit => 'e',
            Choice::Always => 'a',
            Choice::Diff => 'd',
            Choice::Explain => '?',
            Choice::Quit => 'q',
        }
    }

    /// The word shown beside the key, unless a prompt gives the choice a
    /// label of its own.
    pub fn label(self) -> &'static str {
        match self {
            Choice::Yes => "yes",
            Choice::No => "no",
            Choice::Edit => "edit",
            Choice::Always => "always",
            Choice::Diff => "diff",
            Choice::Explain => "explain",
            Choice::Quit => "quit",
        }
    }
}

/// How an answer came about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Reason {
    /// The key of the choice was pressed.
    Pressed,
    /// Enter took the default.
    Default,
    /// A key that is not offered was pressed, which means no.
    Unrecognised,
    /// No answer was given, which means no.
    Dismissed(Dismissed),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Answer {
    pub choice: Choice,
    pub reason: Reason,
}

impl Answer {
    /// No, for `reason`: what pasted text, a dismissal and every answer
    /// that cannot be read come to.
    pub fn no(reason: Reason) -> Answer {
        Answer {
            choice: Choice::No,
            reason,
        }
    }

    pub fn is_yes(&self) -> bool {
        self.choice == Choice::Yes
    }

    /// Ctrl-C was pressed: the user is leaving, not just declining.
    pub fn is_interrupt(&self) -> bool {
        self.reason == Reason::Dismissed(Dismissed::Interrupted)
    }
}

/// A question phrased so that "yes" is the action. Yes and no are always
/// offered; no is the default and the safe choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChoicePrompt {
    question: String,
    options: Vec<(Choice, String)>,
    default: Choice,
    escape: Escape,
}

impl ChoicePrompt {
    pub fn new(question: impl Into<String>) -> ChoicePrompt {
        ChoicePrompt {
            question: question.into(),
            options: vec![
                (Choice::Yes, Choice::Yes.label().to_owned()),
                (Choice::No, Choice::No.label().to_owned()),
            ],
            default: Choice::No,
            escape: Escape::Cancel,
        }
    }

    /// Also offers `choice`.
    pub fn option(self, choice: Choice) -> ChoicePrompt {
        self.option_labelled(choice, choice.label())
    }

    /// Also offers `choice`, described by `label` instead of its usual word:
    /// `always` has to say what it covers and for how long.
    pub fn option_labelled(mut self, choice: Choice, label: impl Into<String>) -> ChoicePrompt {
        self.options.retain(|(offered, _)| *offered != choice);
        self.options.push((choice, label.into()));
        // One order everywhere, whatever order the caller added them in.
        self.options.sort_by_key(|(offered, _)| *offered);
        self
    }

    /// Makes Enter mean yes. Only for an action that changes nothing the
    /// user would miss: never for a file write or a command the policy wants
    /// confirmed.
    pub fn default_yes(mut self) -> ChoicePrompt {
        self.default = Choice::Yes;
        self
    }

    /// What Esc is recorded as: `back` for a step of a flow. Otherwise it
    /// is recorded as the `no` it answers.
    pub fn escape(mut self, escape: Escape) -> ChoicePrompt {
        self.escape = escape;
        self
    }

    /// Asks on stderr and reads one key from the terminal.
    pub fn ask(&self, term: &Term) -> Answer {
        term.interact(&mut Asking(self))
    }

    /// The prompt on one line, `  Run it?  [y] yes  [N] no`, for a surface
    /// that places it itself. [`layout::wrap_line`] fits it to a width.
    pub fn line(&self, look: &Look) -> Line<'static> {
        self.line_asking(&self.question, look)
    }

    fn line_asking(&self, question: &str, look: &Look) -> Line<'static> {
        let dim = look.style(Role::Dim);
        let mut line = Line::from(vec![Span::raw("  "), Span::raw(question.to_owned())]);
        for (choice, label) in &self.options {
            // The default is told apart by more than its colour: its key is
            // the capital, as in the familiar `[Y/n]`.
            let is_default = *choice == self.default;
            let (key, role) = if is_default {
                (choice.key().to_ascii_uppercase(), Role::Accent)
            } else {
                (choice.key(), Role::Body)
            };
            line.spans.extend([
                Span::styled("  [", dim),
                Span::styled(
                    key.to_string(),
                    look.style(role).add_modifier(Modifier::BOLD),
                ),
                Span::styled("] ", dim),
                Span::styled(label.clone(), look.style(role)),
            ]);
        }
        line
    }

    /// The prompt wrapped to the look's width in at most `rows` rows. A
    /// question too long for that loses its middle and keeps the choices: a
    /// prompt taller than the terminal could not be erased once answered.
    fn wrapped(&self, look: &Look, rows: usize) -> Vec<Line<'static>> {
        let wrap = |question: &str| {
            let mut line = self.line_asking(question, look);
            // Where the cursor waits, one space after the last choice.
            line.spans.push(Span::raw(" "));
            layout::wrap_line(&line, look.width(), 2, Breaks::Words)
        };
        let mut lines = wrap(&self.question);
        let question = ansi::visible(&self.question);
        let starts = layout::cluster_starts(&question);
        let mut kept = starts.len();
        while lines.len() > rows && kept > 0 {
            kept = kept * 3 / 4;
            let cut_from = starts.get(kept / 2).copied().unwrap_or(0);
            let cut_to = starts
                .get(starts.len() - (kept - kept / 2))
                .copied()
                .unwrap_or(question.len());
            let (head, tail) = (&question[..cut_from], &question[cut_to..]);
            lines = wrap(&format!("{head}{}{tail}", look.glyphs.ellipsis));
        }
        lines
    }

    /// What a key press answers. Enter takes the default, the key of an
    /// offered choice takes that choice in either case, and every other key
    /// means no: Esc, Ctrl-C, Ctrl-D, a letter held with Ctrl or Alt, a key
    /// that is not offered. `None` is a key that is no attempt to answer, a
    /// lock or modifier key on its own, and leaves the prompt open.
    ///
    /// Pasted text is never an answer: it is `Answer::no(Reason::Unrecognised)`.
    pub fn answer(&self, key: KeyEvent) -> Option<Answer> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        let held = key
            .modifiers
            .intersection(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let control = held == KeyModifiers::CONTROL;
        Some(match key.code {
            KeyCode::Enter => Answer {
                choice: self.default,
                reason: Reason::Default,
            },
            KeyCode::Esc => Answer::no(Reason::Dismissed(Dismissed::Escaped)),
            KeyCode::Char('c') if control => Answer::no(Reason::Dismissed(Dismissed::Interrupted)),
            KeyCode::Char('d') if control => Answer::no(Reason::Dismissed(Dismissed::EndOfInput)),
            KeyCode::Char(pressed) if held.is_empty() => {
                let pressed = pressed.to_ascii_lowercase();
                match self
                    .options
                    .iter()
                    .find(|(choice, _)| choice.key() == pressed)
                {
                    Some((choice, _)) => Answer {
                        choice: *choice,
                        reason: Reason::Pressed,
                    },
                    None => Answer::no(Reason::Unrecognised),
                }
            }
            // A lock or modifier key on its own is not an attempt to answer.
            KeyCode::Modifier(_) | KeyCode::CapsLock | KeyCode::NumLock | KeyCode::ScrollLock => {
                return None;
            }
            _ => Answer::no(Reason::Unrecognised),
        })
    }

    /// The line that takes the prompt's place once it is answered:
    /// `  Run it?  yes`.
    pub fn record(&self, answer: &Answer, look: &Look) -> Line<'static> {
        let dim = look.style(Role::Dim);
        let escaped = answer.reason == Reason::Dismissed(Dismissed::Escaped);
        let label = if escaped && self.escape == Escape::Back {
            Escape::Back.hint()
        } else {
            self.options
                .iter()
                .find(|(offered, _)| *offered == answer.choice)
                .map_or(answer.choice.label(), |(_, label)| label)
        };
        let mut line = Line::from(vec![
            Span::raw("  "),
            Span::styled(self.question.clone(), dim),
            Span::raw("  "),
            Span::raw(label.to_owned()),
        ]);
        let note = match answer.reason {
            Reason::Pressed | Reason::Default | Reason::Dismissed(Dismissed::Escaped) => None,
            Reason::Unrecognised => Some("unrecognised key".to_owned()),
            Reason::Dismissed(why) => Some(why.to_string()),
        };
        if let Some(note) = note {
            line.spans.push(Span::styled(format!(" ({note})"), dim));
        }
        line
    }
}

struct Asking<'a>(&'a ChoicePrompt);

impl Interaction for Asking<'_> {
    type Output = Answer;

    const ONE_KEY: bool = true;

    fn frame(&mut self, look: &Look, rows: usize) -> Frame {
        Frame {
            lines: self.0.wrapped(look, rows),
            caret: None,
        }
    }

    fn on_input(&mut self, input: Input) -> Option<Answer> {
        match input {
            Input::Key(key) => self.0.answer(key),
            // Pasted text is not a decision.
            Input::Paste(_) => Some(Answer::no(Reason::Unrecognised)),
        }
    }

    fn dismissed(&self, why: Dismissed) -> Answer {
        Answer::no(Reason::Dismissed(why))
    }

    fn record(&self, answer: &Answer, look: &Look) -> Line<'static> {
        self.0.record(answer, look)
    }
}
