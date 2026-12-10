//! Typing one line: a name, a URL, or a secret that must not be shown.

use crossterm::event::{KeyCode, KeyModifiers};
use gpterminal_core::Redactor;
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::{Escape, KeyHints, Look};
use crate::layout;
use crate::style::Role;
use crate::term::{Dismissed, Frame, Input, Interaction, Term, typed_char};

/// The characters of a secret's record: enough to show that something was
/// entered, the same for every length.
const RECORD_MASK: usize = 4;

/// One line of text with a cursor in it. The cursor is a byte offset that
/// always sits between two grapheme clusters, so an accent stays with its
/// letter and an emoji joined from several code points is stepped over and
/// deleted whole.
#[derive(Debug, Default)]
struct Editor {
    text: String,
    cursor: usize,
}

impl Editor {
    fn with(text: &str) -> Editor {
        Editor {
            text: text.to_owned(),
            cursor: text.len(),
        }
    }

    fn before(&self) -> usize {
        layout::cluster_starts(&self.text)
            .into_iter()
            .rev()
            .find(|&start| start < self.cursor)
            .unwrap_or(0)
    }

    fn after(&self) -> usize {
        layout::cluster_starts(&self.text)
            .into_iter()
            .find(|&start| start > self.cursor)
            .unwrap_or(self.text.len())
    }

    fn insert(&mut self, text: &str) {
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    fn delete_back_to(&mut self, start: usize) {
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    /// Where the word before the cursor starts, skipping the spaces between.
    fn word_start(&self) -> usize {
        let head = self.text[..self.cursor].trim_end_matches(' ');
        head.rfind(' ').map_or(0, |space| space + 1)
    }

    /// The keys that move and delete. Typed characters are inserted by the
    /// caller, which knows which key presses type one.
    fn on_key(&mut self, code: KeyCode, control: bool) {
        match code {
            KeyCode::Left => self.cursor = self.before(),
            KeyCode::Right => self.cursor = self.after(),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.text.len(),
            KeyCode::Char('a') if control => self.cursor = 0,
            KeyCode::Char('e') if control => self.cursor = self.text.len(),
            KeyCode::Backspace => self.delete_back_to(self.before()),
            KeyCode::Delete => self.text.replace_range(self.cursor..self.after(), ""),
            KeyCode::Char('d') if control => self.text.replace_range(self.cursor..self.after(), ""),
            KeyCode::Char('u') if control => self.delete_back_to(0),
            KeyCode::Char('k') if control => self.text.truncate(self.cursor),
            KeyCode::Char('w') if control => self.delete_back_to(self.word_start()),
            _ => {}
        }
    }
}

/// A labelled line of text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextInput {
    label: String,
    initial: String,
    escape: Escape,
    url: bool,
}

impl TextInput {
    pub fn new(label: impl Into<String>) -> TextInput {
        TextInput {
            label: label.into(),
            initial: String::new(),
            escape: Escape::Cancel,
            url: false,
        }
    }

    /// What the line holds to begin with: the current value, which Enter
    /// keeps and typing edits.
    pub fn initial(mut self, text: impl Into<String>) -> TextInput {
        self.initial = text.into();
        self
    }

    /// What Esc is called: `back` for a step of a flow.
    pub fn escape(mut self, escape: Escape) -> TextInput {
        self.escape = escape;
        self
    }

    /// The line is a URL, which can carry a password
    /// (`https://user:secret@host`). It is shown as typed while the prompt
    /// is open; the record left in the scrollback masks it.
    pub fn url(mut self) -> TextInput {
        self.url = true;
        self
    }

    /// Asks on stderr. Enter returns the line, which may be empty.
    pub fn read(&self, term: &Term) -> Result<String, Dismissed> {
        term.interact(&mut Entering {
            label: &self.label,
            editor: Editor::with(&self.initial),
            shown: if self.url { Shown::Url } else { Shown::Text },
            escape: self.escape,
        })
    }
}

/// A labelled line whose characters are never shown: each is drawn as a
/// bullet, and the record left behind says only how long the entry was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretInput {
    label: String,
    escape: Escape,
}

impl SecretInput {
    pub fn new(label: impl Into<String>) -> SecretInput {
        SecretInput {
            label: label.into(),
            escape: Escape::Cancel,
        }
    }

    /// What Esc is called: `back` for a step of a flow.
    pub fn escape(mut self, escape: Escape) -> SecretInput {
        self.escape = escape;
        self
    }

    /// Asks on stderr. Enter returns what was typed or pasted, which may be
    /// empty.
    pub fn read(&self, term: &Term) -> Result<String, Dismissed> {
        term.interact(&mut Entering {
            label: &self.label,
            editor: Editor::default(),
            shown: Shown::Secret,
            escape: self.escape,
        })
    }
}

/// How the line is shown, while it is typed and in its record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shown {
    Text,
    /// As typed while it is typed; the record masks a password.
    Url,
    /// As bullets; the record says only how long it was.
    Secret,
}

struct Entering<'a> {
    label: &'a str,
    editor: Editor,
    shown: Shown,
    escape: Escape,
}

impl Entering<'_> {
    /// What stands on screen for `text`.
    fn shown(&self, text: &str, look: &Look) -> String {
        if self.shown == Shown::Secret {
            look.glyphs
                .bullet
                .repeat(layout::cluster_starts(text).len())
        } else {
            text.to_owned()
        }
    }
}

impl Interaction for Entering<'_> {
    type Output = Result<String, Dismissed>;

    const TAKES_TEXT: bool = true;

    fn frame(&mut self, look: &Look, _rows: usize) -> Frame {
        let dim = look.style(Role::Dim);
        let lead = Line::from(vec![
            Span::raw("  "),
            Span::raw(self.label.to_owned()),
            Span::raw("  "),
        ]);
        let lead_width = layout::line_width(&lead);
        let (before, after) = self.editor.text.split_at(self.editor.cursor);
        let before = layout::clean(&Span::raw(self.shown(before, look)).into());
        let after = layout::clean(&Span::raw(self.shown(after, look)).into());

        // One column stays free for the cursor at the end of the text. When
        // the text is longer than the room, its start scrolls out of view.
        let room = look.width().saturating_sub(lead_width + 1);
        let before_width = layout::line_width(&before);
        let ellipsis = look.glyphs.ellipsis;
        let mut line = lead;
        let caret = if before_width <= room {
            line.spans.extend(before.spans);
            before_width
        } else {
            let text: String = before.spans.iter().map(|s| s.content.as_ref()).collect();
            let keep = room.saturating_sub(ellipsis.width());
            let mut start = text.len();
            let mut kept = 0;
            for (index, c) in text.char_indices().rev() {
                kept += c.width().unwrap_or(0);
                if kept > keep {
                    break;
                }
                start = index;
            }
            let tail = &text[start..];
            line.spans
                .extend([Span::styled(ellipsis, dim), Span::raw(tail.to_owned())]);
            ellipsis.width() + tail.width()
        };
        line.spans.extend(after.spans);

        let hints = KeyHints::new([("enter", "confirm"), ("esc", self.escape.hint())]);
        let footer_room = Look::sized(look.theme, look.glyphs, look.width().saturating_sub(2));
        let mut footer = Line::from(Span::raw("  "));
        footer.spans.extend(hints.line(&footer_room).spans);
        Frame {
            lines: vec![line, footer],
            caret: Some((0, lead_width + caret)),
        }
    }

    fn on_input(&mut self, input: Input) -> Option<Self::Output> {
        let key = match input {
            Input::Key(key) => key,
            Input::Paste(text) => {
                // A pasted line break must not submit, and a secret copied
                // with its trailing newline is still the same secret.
                let pasted: String = text
                    .trim_matches(['\r', '\n'])
                    .chars()
                    .filter_map(|c| match c {
                        c if !c.is_control() => Some(c),
                        _ if self.shown == Shown::Secret => None,
                        _ => Some(' '),
                    })
                    .collect();
                self.editor.insert(&pasted);
                return None;
            }
        };
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Enter => return Some(Ok(std::mem::take(&mut self.editor.text))),
            KeyCode::Esc => return Some(Err(Dismissed::Escaped)),
            _ => {}
        }
        if let Some(typed) = typed_char(&key) {
            self.editor.insert(typed.encode_utf8(&mut [0; 4]));
        } else if !key.modifiers.contains(KeyModifiers::ALT) {
            // With Alt held it would be a shortcut, and this line has none.
            if key.code == KeyCode::Char('d') && control && self.editor.text.is_empty() {
                return Some(Err(Dismissed::EndOfInput));
            }
            self.editor.on_key(key.code, control);
        }
        None
    }

    fn dismissed(&self, why: Dismissed) -> Self::Output {
        Err(why)
    }

    fn record(&self, output: &Self::Output, look: &Look) -> Line<'static> {
        let dim = look.style(Role::Dim);
        let mut line = Line::from(vec![
            Span::raw("  "),
            Span::styled(self.label.to_owned(), dim),
            Span::raw("  "),
        ]);
        match output {
            Err(why) => line.spans.push(Span::styled(self.escape.record(*why), dim)),
            Ok(text) if text.is_empty() => line.spans.push(Span::styled("(empty)", dim)),
            Ok(text) if self.shown == Shown::Secret => {
                let count = text.chars().count();
                let unit = if count == 1 {
                    "character"
                } else {
                    "characters"
                };
                line.spans.extend([
                    Span::raw(look.glyphs.bullet.repeat(RECORD_MASK)),
                    Span::styled(format!(" ({count} {unit})"), dim),
                ]);
            }
            Ok(text) if self.shown == Shown::Url => {
                line.spans.push(Span::raw(Redactor::new().redact_url(text)));
            }
            Ok(text) => line.spans.push(Span::raw(text.clone())),
        }
        line
    }
}
