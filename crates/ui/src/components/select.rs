//! Picking one item from a list:
//!
//! ```text
//!   Provider
//!   ❯ openai     OpenAI and compatible servers
//!     anthropic  Claude models
//!   up/down move · enter select · type to filter · esc cancel
//! ```
//!
//! Inside a multi-step flow Esc is labelled `back` ([`Escape::Back`]).

use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::{Escape, KeyHints, Look};
use crate::ansi;
use crate::layout;
use crate::style::Role;
use crate::term::{Dismissed, Frame, Input, Interaction, Term, typed_char};

/// The most rows of the list shown at once.
const MAX_VISIBLE: usize = 10;
/// Rows of the frame that are not list rows: title, position, key hints.
const CHROME_ROWS: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Item {
    label: String,
    detail: String,
}

/// A titled list. Arrow keys or `j`/`k` move, Enter selects, typing narrows
/// the list to the items that contain what was typed, Esc cancels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Select {
    title: String,
    items: Vec<Item>,
    start: usize,
    escape: Escape,
}

impl Select {
    pub fn new(title: impl Into<String>) -> Select {
        Select {
            title: title.into(),
            items: Vec::new(),
            start: 0,
            escape: Escape::Cancel,
        }
    }

    /// Adds an item. `detail` is shown dim beside the label and may be
    /// empty.
    pub fn item(mut self, label: impl Into<String>, detail: impl Into<String>) -> Select {
        self.items.push(Item {
            label: label.into(),
            detail: detail.into(),
        });
        self
    }

    /// The item the list opens on: the current value, when there is one.
    pub fn starting_at(mut self, index: usize) -> Select {
        self.start = index;
        self
    }

    /// What Esc is called: `back` for a step of a flow.
    pub fn escape(mut self, escape: Escape) -> Select {
        self.escape = escape;
        self
    }

    /// Shows the list on stderr and returns the index of the chosen item.
    pub fn pick(&self, term: &Term) -> Result<usize, Dismissed> {
        term.interact(&mut Picking {
            select: self,
            filter: String::new(),
            position: self.start.min(self.items.len().saturating_sub(1)),
            top: 0,
            visible: MAX_VISIBLE,
        })
    }
}

struct Picking<'a> {
    select: &'a Select,
    filter: String,
    /// Index into the matching items.
    position: usize,
    /// The first matching item on screen.
    top: usize,
    /// List rows in the last frame; a page for PgUp and PgDn.
    visible: usize,
}

impl Picking<'_> {
    /// Indices of the items that contain the filter, ignoring case.
    fn matches(&self) -> Vec<usize> {
        let wanted = self.filter.to_lowercase();
        self.select
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                item.label.to_lowercase().contains(&wanted)
                    || item.detail.to_lowercase().contains(&wanted)
            })
            .map(|(index, _)| index)
            .collect()
    }

    fn move_to(&mut self, position: usize) {
        self.position = position.min(self.matches().len().saturating_sub(1));
    }

    fn refilter(&mut self) {
        self.position = 0;
        self.top = 0;
    }
}

impl Interaction for Picking<'_> {
    type Output = Result<usize, Dismissed>;

    const HIDES_CURSOR: bool = true;
    const TAKES_TEXT: bool = true;

    fn frame(&mut self, look: &Look, rows: usize) -> Frame {
        let dim = look.style(Role::Dim);
        let accent = look.style(Role::Accent);
        let matches = self.matches();
        self.visible = rows.saturating_sub(CHROME_ROWS).clamp(1, MAX_VISIBLE);
        if self.position < self.top {
            self.top = self.position;
        } else if self.position >= self.top + self.visible {
            self.top = self.position + 1 - self.visible;
        }

        let mut title = Line::from(vec![Span::raw("  "), Span::raw(self.select.title.clone())]);
        if !self.filter.is_empty() {
            title.spans.extend([
                Span::styled("  filter: ", dim),
                Span::raw(self.filter.clone()),
            ]);
        }
        let mut lines = vec![title];

        // Padded to the longest label of the whole list, so the details do
        // not shift sideways while the filter changes.
        let label_width = self
            .select
            .items
            .iter()
            .map(|item| ansi::visible(&item.label).width())
            .max()
            .unwrap_or(0);
        let marker_width = look.glyphs.prompt.width() + 1;
        let shown = matches.iter().enumerate().skip(self.top).take(self.visible);
        for (row, &index) in shown {
            let item = &self.select.items[index];
            let selected = row == self.position;
            let mut line = if selected {
                Line::from(vec![
                    Span::raw("  "),
                    Span::styled(look.glyphs.prompt, accent),
                    Span::raw(" "),
                    Span::styled(item.label.clone(), accent),
                ])
            } else {
                Line::from(vec![
                    Span::raw(" ".repeat(2 + marker_width)),
                    Span::raw(item.label.clone()),
                ])
            };
            if !item.detail.is_empty() {
                line = layout::pad(layout::clean(&line), 2 + marker_width + label_width + 2);
                line.spans.push(Span::styled(item.detail.clone(), dim));
            }
            lines.push(line);
        }
        let indent = " ".repeat(2 + marker_width);
        if matches.is_empty() {
            lines.push(Line::from(vec![
                Span::raw(indent),
                Span::styled("no matches", dim),
            ]));
        } else if matches.len() > self.visible {
            let last = (self.top + self.visible).min(matches.len());
            let position = format!("{}-{} of {}", self.top + 1, last, matches.len());
            lines.push(Line::from(vec![
                Span::raw(indent),
                Span::styled(position, dim),
            ]));
        }

        let escape = if self.filter.is_empty() {
            self.select.escape.hint()
        } else {
            "clear filter"
        };
        let hints = KeyHints::new([
            ("up/down", "move"),
            ("enter", "select"),
            ("type", "to filter"),
            ("esc", escape),
        ]);
        let room = Look::sized(look.theme, look.glyphs, look.width().saturating_sub(2));
        let mut footer = Line::from(Span::raw("  "));
        footer.spans.extend(hints.line(&room).spans);
        lines.push(footer);
        Frame { lines, caret: None }
    }

    fn on_input(&mut self, input: Input) -> Option<Self::Output> {
        let key = match input {
            Input::Key(key) => key,
            Input::Paste(text) => {
                self.filter.extend(text.chars().filter(|c| !c.is_control()));
                self.refilter();
                return None;
            }
        };
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let typed = typed_char(&key);
        // `j` and `k` move only while nothing has been typed; after that
        // they are letters like any other.
        let browsing = self.filter.is_empty() && typed.is_some();
        match key.code {
            KeyCode::Enter => {
                return self.matches().get(self.position).map(|&index| Ok(index));
            }
            KeyCode::Esc if self.filter.is_empty() => return Some(Err(Dismissed::Escaped)),
            KeyCode::Esc => {
                self.filter.clear();
                self.refilter();
            }
            KeyCode::Up => self.move_to(self.position.saturating_sub(1)),
            KeyCode::Down => self.move_to(self.position + 1),
            KeyCode::Char('k') if browsing => self.move_to(self.position.saturating_sub(1)),
            KeyCode::Char('j') if browsing => self.move_to(self.position + 1),
            KeyCode::PageUp => self.move_to(self.position.saturating_sub(self.visible)),
            KeyCode::PageDown => self.move_to(self.position + self.visible),
            KeyCode::Home => self.move_to(0),
            KeyCode::End => self.move_to(usize::MAX),
            KeyCode::Backspace => {
                let last = layout::cluster_starts(&self.filter).pop().unwrap_or(0);
                self.filter.truncate(last);
                self.refilter();
            }
            KeyCode::Char(_) if typed.is_some() => {
                self.filter.extend(typed);
                self.refilter();
            }
            // From here on a character is held with Ctrl or Alt: a shortcut.
            KeyCode::Char('d') if control && self.filter.is_empty() => {
                return Some(Err(Dismissed::EndOfInput));
            }
            KeyCode::Char('p') if control => self.move_to(self.position.saturating_sub(1)),
            KeyCode::Char('n') if control => self.move_to(self.position + 1),
            KeyCode::Char('u') if control => {
                self.filter.clear();
                self.refilter();
            }
            _ => {}
        }
        None
    }

    fn dismissed(&self, why: Dismissed) -> Self::Output {
        Err(why)
    }

    fn record(&self, output: &Self::Output, look: &Look) -> Line<'static> {
        let dim = look.style(Role::Dim);
        let outcome = match output {
            Ok(index) => Span::raw(self.select.items[*index].label.clone()),
            Err(why) => Span::styled(self.select.escape.record(*why), dim),
        };
        Line::from(vec![
            Span::raw("  "),
            Span::styled(self.select.title.clone(), dim),
            Span::raw("  "),
            outcome,
        ])
    }
}
